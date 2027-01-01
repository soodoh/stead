import { expect, mock, test } from "bun:test";
import type {
	ExtensionAPI,
	ExtensionCommandContext,
	ExtensionContext,
	McpServerConfig,
	ModelInfo,
	SessionEntry,
	ToolDefinition,
} from "@earendil-works/pi-coding-agent";

mock.module("@earendil-works/pi-coding-agent", () => ({ VERSION: "1.10.0" }));
const { default: stead } = await import("./stead.ts");

/** A session tree that works like pi's. */
class Session {
	entries: SessionEntry[] = [];
	leaf: string | null = null;
	constructor(readonly id: string) {}
	add(role: string, fields: Partial<SessionEntry> = {}): string {
		const id = `e${this.entries.length + 1}`;
		const message = { role, timestamp: this.entries.length + 1 };
		const entry = { type: "message", id, parentId: this.leaf, message };
		this.entries.push({ ...entry, ...fields });
		this.leaf = id;
		return id;
	}
	getSessionId = () => this.id;
	getLeafId = () => this.leaf;
	getEntry = (id: string) => this.entries.find((entry) => entry.id === id);
	getEntries = () => [...this.entries];
	branch(id: string) {
		this.leaf = id;
	}
	resetLeaf() {
		this.leaf = null;
	}
	appendCustomEntry = (type: string) =>
		this.add("", { type: `custom:${type}`, message: undefined });
	/** The ids a model would see, as pi resumes them from the file: from its last entry. */
	resumed(): string[] {
		const ids: string[] = [];
		let entry = this.entries.at(-1);
		while (entry) {
			if (entry.message) {
				ids.unshift(entry.id);
			}
			const { parentId } = entry;
			entry = this.entries.find(({ id }) => id === parentId);
		}
		return ids;
	}
}

interface Dialog {
	title: string;
	placeholder: string;
	timeout: number | undefined;
	answer(value: string | undefined): void;
}

type Handler = Parameters<ExtensionAPI["on"]>[1];

type FlagSpec =
	| {
			description?: string;
			type: "boolean";
			default?: boolean;
	  }
	| {
			description?: string;
			type: "string";
			default?: string;
	  };

interface StartOptions {
	active?: string[];
	model?: ModelInfo;
	flags?: Record<string, boolean | string | undefined>;
	supportsMcp?: boolean;
	registerMcpError?: Error;
}

/**
 * pi with only this extension, in a session. `active` are the tools that are active when the
 * extension has loaded.
 */
function start(
	session: Session,
	mode: ExtensionContext["mode"],
	activeOrOptions: string[] | StartOptions = ["read"],
) {
	const options: StartOptions = Array.isArray(activeOrOptions)
		? { active: activeOrOptions }
		: activeOrOptions;
	let active = options.active ?? ["read"];
	const handlers = new Map<string, Handler[]>();
	const flags = new Map<string, FlagSpec>();
	const flagValues = new Map<string, boolean | string | undefined>(
		Object.entries(options.flags ?? {}),
	);
	const tools = new Map<string, ToolDefinition<never>>();
	const mcpServers: { name: string; config: McpServerConfig }[] = [];
	let toolsAtTarget: string[] | undefined;
	/** The dialogs that wait for an answer. */
	const dialogs: Dialog[] = [];
	let rewind: (args: string, ctx: ExtensionCommandContext) => Promise<void>;
	const reports: unknown[] = [];
	const ctx: ExtensionCommandContext = {
		mode,
		model: options.model,
		sessionManager: session,
		ui: {
			setStatus(key: string, text: string | undefined) {
				expect(key).toBe("stead");
				reports.push(JSON.parse(text ?? ""));
			},
			input: (title, placeholder = "", { signal, timeout } = {}) =>
				new Promise<string | undefined>((resolve) => {
					signal?.addEventListener("abort", () => resolve(undefined));
					dialogs.push({ title, placeholder, timeout, answer: resolve });
				}),
		},
		waitForIdle: async () => {},
		navigateTree: async (id: string): Promise<{ cancelled: boolean }> => {
			session.leaf = id;
			// pi goes back to the tools that were active there.
			active = toolsAtTarget ?? active;
			await emit("session_tree");
			return { cancelled: false };
		},
	};
	const api: ExtensionAPI = {
		on(event, handler) {
			const list = handlers.get(event) ?? [];
			list.push(handler);
			handlers.set(event, list);
		},
		registerFlag: (name, spec) => flags.set(name, spec),
		getFlag: (name) => flagValues.get(name),
		registerCommand(name, command) {
			expect(name).toBe("stead-rewind");
			rewind = command.handler;
		},
		registerTool: (tool) => tools.set(tool.name, tool),
		getActiveTools: () => [...active],
		setActiveTools(names) {
			active = names;
		},
	};
	if (options.supportsMcp !== false) {
		api.registerMcpServer = (name, config) => {
			if (options.registerMcpError) {
				throw options.registerMcpError;
			}
			mcpServers.push({ name, config });
		};
	}
	stead(api);
	const emit = async (event: string, payload: unknown = {}) => {
		for (const handler of handlers.get(event) ?? []) {
			await handler(payload, ctx);
		}
		return reports.splice(0);
	};
	const emitResult = async (event: string, payload: unknown = {}) => {
		let last: unknown;
		for (const handler of handlers.get(event) ?? []) {
			const result = await handler(payload, ctx);
			if (result !== undefined) {
				last = result;
			}
		}
		return last;
	};
	/** Has the model ask, and returns the dialog that this opens and the result of the call. */
	const ask = (input: unknown, signal?: AbortSignal) => {
		const tool = tools.get("ask_user_question");
		if (!tool) {
			throw new Error("there is no question tool");
		}
		const result = tool.execute(
			"call-1",
			input as never,
			signal,
			undefined,
			ctx,
		);
		const [dialog, ...others] = dialogs.splice(0);
		if (!dialog || others.length > 0) {
			throw new Error("a call has to open one dialog");
		}
		return { dialog, result };
	};
	return {
		ctx,
		flags,
		setFlag(name: string, value: boolean | string | undefined) {
			flagValues.set(name, value);
		},
		emit,
		emitResult,
		setToolsAtTarget(names: string[]) {
			toolsAtTarget = names;
		},
		ask,
		tools,
		mcpServers,
		activeTools: () => active,
		rewind: (args: string) => rewind(args, ctx),
	};
}

test("RPC mode reports the session and then each new entry once", async () => {
	const session = new Session("s1");
	session.add("user");
	const pi = start(session, "rpc");
	expect(await pi.emit("session_start")).toEqual([
		{ type: "session", id: "s1", version: "1.10.0" },
		{ type: "fast_mode", available: false, enabled: false },
	]);
	expect(await pi.emit("message_start")).toEqual([]);
	session.add("assistant");
	session.add("", { type: "model_change", message: undefined });
	session.add("toolResult");
	expect(await pi.emit("turn_end")).toEqual([
		{ type: "entry", id: "e2", role: "assistant", timestamp: 2 },
		{ type: "entry", id: "e4", role: "toolResult", timestamp: 4 },
	]);
	expect(await pi.emit("agent_end")).toEqual([]);
});

test("other modes report no entries", async () => {
	for (const mode of ["tui", "json", "print"] as const) {
		const session = new Session("s1");
		const pi = start(session, mode);
		expect(await pi.emit("session_start")).toEqual([]);
		session.add("user");
		expect(await pi.emit("message_start")).toEqual([]);
	}
});

test("a rewind keeps the target as the last entry, also once pi resumes", async () => {
	const session = new Session("s1");
	for (const role of [
		"user",
		"assistant",
		"toolResult",
		"toolResult",
		"assistant",
	]) {
		session.add(role);
	}
	const pi = start(session, "rpc");
	await pi.emit("session_start");
	// A tool call keeps all the results.
	await pi.rewind("e2");
	expect(session.resumed()).toEqual(["e1", "e2", "e3", "e4"]);
	expect(session.leaf).toBe(session.entries.at(-1)?.id as string);
	// A user message stays, although pi would go to the entry before it.
	await pi.rewind("e1");
	expect(session.resumed()).toEqual(["e1"]);
	// What a rewind left can come back.
	await pi.rewind("e5");
	expect(session.resumed()).toEqual(["e1", "e2", "e3", "e4", "e5"]);
});

test("a rewind keeps results that another extension's entries come between", async () => {
	const session = new Session("s1");
	session.add("assistant");
	session.add("", { type: "custom", message: undefined });
	session.add("toolResult");
	session.add("", { type: "custom", message: undefined });
	session.add("assistant");
	await start(session, "rpc").rewind("e1");
	expect(session.resumed()).toEqual(["e1", "e3"]);
});

test("a rewind to the end keeps the whole conversation", async () => {
	const session = new Session("s1");
	session.add("user");
	const pi = start(session, "rpc");
	await pi.rewind("e1");
	expect(session.resumed()).toEqual(["e1"]);
});

test("a rewind that fails leaves the conversation as it was", async () => {
	const session = new Session("s1");
	session.add("user");
	session.add("assistant");
	const pi = start(session, "rpc");
	await expect(pi.rewind("nope")).rejects.toThrow("no entry nope");
	expect(session.entries).toHaveLength(2);
	pi.ctx.navigateTree = async () => ({ cancelled: true });
	await expect(pi.rewind("e1")).rejects.toThrow("cancelled");
	expect(session.resumed()).toEqual(["e1", "e2"]);
});

const questions = [
	{
		question: "Which color should the button have?",
		header: "Color",
		options: [
			{ label: "Red", description: "Stands out", preview: "`#f00`" },
			{ label: "Blue", description: "Fits the logo" },
		],
	},
	{
		question: "Which sizes do you need?",
		header: "Sizes",
		multiSelect: true,
		options: [
			{ label: "Small", description: "16 px" },
			{ label: "Large", description: "64 px" },
		],
	},
];

/** pi in RPC mode, started. */
async function running() {
	const pi = start(new Session("s1"), "rpc");
	await pi.emit("session_start");
	return pi;
}

test("RPC mode has a question tool that the model calls directly", async () => {
	const pi = start(new Session("s1"), "rpc");
	// pi refuses to start if two extensions have registered the same tool by then.
	expect(pi.tools.size).toBe(0);
	await pi.emit("session_start");
	expect([...pi.tools.keys()]).toEqual(["ask_user_question"]);
	expect(pi.tools.get("ask_user_question")?.exposure).toBe("model-only");
	expect(pi.activeTools()).toEqual(["read", "ask_user_question"]);
});

test("the question tool takes over the name from an active one", async () => {
	const active = ["ask_user_question", "read"];
	const pi = start(new Session("s1"), "rpc", active);
	await pi.emit("session_start");
	expect(pi.tools.has("ask_user_question")).toBe(true);
	expect(pi.activeTools()).toEqual(active);
});

test("a rewind to where the question tool was off leaves it on", async () => {
	const session = new Session("s1");
	session.add("user");
	const pi = start(session, "rpc");
	await pi.emit("session_start");
	pi.setToolsAtTarget(["read"]);
	await pi.rewind("e1");
	expect(pi.activeTools()).toEqual(["read", "ask_user_question"]);
});

test("other modes leave the question tool of another extension alone", async () => {
	for (const mode of ["tui", "json", "print"] as const) {
		const active = ["read", "ask_user_question"];
		const pi = start(new Session("s1"), mode, active);
		await pi.emit("session_start");
		await pi.emit("session_tree");
		expect(pi.tools.size).toBe(0);
		expect(pi.activeTools()).toBe(active);
	}
});

test("a call asks all its questions in one dialog without a timeout", async () => {
	const { dialog } = (await running()).ask({ questions });
	expect(dialog.title).toBe("stead:questions");
	expect(dialog.timeout).toBeUndefined();
	const free = { free_text: true, required: false };
	expect(JSON.parse(dialog.placeholder)).toEqual({
		call_id: "call-1",
		questions: [
			{
				id: "1",
				header: "Color",
				text: "Which color should the button have?",
				options: [
					{
						id: "1",
						label: "Red",
						description: "Stands out",
						preview: "`#f00`",
					},
					{ id: "2", label: "Blue", description: "Fits the logo" },
				],
				multi_select: false,
				...free,
			},
			{
				id: "2",
				header: "Sizes",
				text: "Which sizes do you need?",
				options: [
					{ id: "1", label: "Small", description: "16 px" },
					{ id: "2", label: "Large", description: "64 px" },
				],
				multi_select: true,
				...free,
			},
		],
	});
});

/** What the model reads once the user has replied. */
async function told(reply: unknown): Promise<string | undefined> {
	const { dialog, result } = (await running()).ask({ questions });
	dialog.answer(JSON.stringify(reply));
	return (await result).content[0]?.text;
}

test("the model reads each answer with its question", async () => {
	const answers = [
		{ question_id: "2", selected: ["1", "2"], text: "and 128 px" },
		{ question_id: "1", selected: ["2"] },
	];
	expect(await told({ type: "answered", answers })).toBe(
		[
			"The user replied to your questions.",
			"Question: Which color should the button have?\nSelected: Blue",
			"Question: Which sizes do you need?\nSelected: Small, Large\nIn the user's own words: and 128 px",
		].join("\n\n"),
	);
});

test("the model reads which questions the user skipped", async () => {
	const answers = [
		{ question_id: "1", text: "Green" },
		// Blank text says as little as none.
		{ question_id: "2", text: " " },
	];
	expect(await told({ type: "answered", answers })).toBe(
		[
			"The user replied to your questions.",
			"Question: Which color should the button have?\nIn the user's own words: Green",
			"Question: Which sizes do you need?\nSkipped: the user chose not to answer this one.",
		].join("\n\n"),
	);
});

test("the model reads that a user who dismisses the questions replies in chat", async () => {
	expect(await told({ type: "dismissed" })).toBe(
		"The user closed the questions without answering them and will reply in chat instead. " +
			"Don't ask them again. End your turn and wait for the user's message.",
	);
});

test("a call whose Turn is stopped fails, however pi learns of it", async () => {
	const stopped = "The user stopped you before answering the questions.";
	const cancelled = (await running()).ask({ questions });
	cancelled.dialog.answer(undefined);
	await expect(cancelled.result).rejects.toThrow(stopped);
	const abort = new AbortController();
	const aborted = (await running()).ask({ questions }, abort.signal);
	abort.abort();
	await expect(aborted.result).rejects.toThrow(stopped);
});

// --- Fast mode ----------------------------------------------------------------------------

const FABLE: ModelInfo = {
	provider: "anthropic",
	api: "anthropic-messages",
	id: "claude-fable-5-2",
};
const OPUS: ModelInfo = {
	provider: "anthropic",
	api: "anthropic-messages",
	id: "claude-opus-5-5",
};
const OTHER_MODELS: { label: string; model: ModelInfo | undefined }[] = [
	{ label: "undefined", model: undefined },
	{
		label: "anthropic non-fast model",
		model: {
			provider: "anthropic",
			api: "anthropic-messages",
			id: "claude-sonnet-4-6",
		},
	},
	{
		label: "anthropic wrong api",
		model: {
			provider: "anthropic",
			api: "openai-completions",
			id: "claude-opus-5-5",
		},
	},
	{
		label: "openai",
		model: {
			provider: "openai",
			api: "openai-responses",
			id: "gpt-5",
		},
	},
	{
		label: "cliproxyapi reusing opus id",
		model: {
			provider: "cliproxyapi",
			api: "anthropic-messages",
			id: "claude-opus-5-5",
		},
	},
	{
		label: "cliproxyapi reusing fable id",
		model: {
			provider: "cliproxyapi",
			api: "anthropic-messages",
			id: "claude-fable-5-2",
		},
	},
	{
		label: "virtual model",
		model: {
			provider: "anthropic",
			api: "pi-virtual",
			id: "claude-opus-5-5",
		},
	},
	{
		label: "virtual router model",
		model: {
			provider: "stead-router",
			api: "pi-virtual",
			id: "auto",
		},
	},
];

test("registers stead-fast flag and re-reads it at every session_start", async () => {
	const pi = start(new Session("s1"), "rpc", {
		model: OPUS,
		flags: { "stead-fast": true },
	});
	expect(pi.flags.get("stead-fast")).toEqual({
		description: "Enable Anthropic fast mode (used by Stead)",
		type: "boolean",
		default: false,
	});
	expect(await pi.emit("session_start")).toEqual([
		{ type: "session", id: "s1", version: "1.10.0" },
		{ type: "fast_mode", available: true, enabled: true },
	]);
	// A Fresh session fires session_start again and keeps the flag.
	expect(await pi.emit("session_start")).toEqual([
		{ type: "session", id: "s1", version: "1.10.0" },
		{ type: "fast_mode", available: true, enabled: true },
	]);
	// Changing the flag is picked up on the next session_start.
	pi.setFlag("stead-fast", false);
	expect(await pi.emit("session_start")).toEqual([
		{ type: "session", id: "s1", version: "1.10.0" },
		{ type: "fast_mode", available: true, enabled: false },
	]);
	expect(
		await pi.emitResult("before_provider_request", {
			type: "before_provider_request",
			payload: { model: OPUS.id, max_tokens: 100 },
		}),
	).toBeUndefined();
});

test("before_provider_request adds speed: fast only for direct Anthropic fast models when flagged", async () => {
	for (const model of [FABLE, OPUS]) {
		const pi = start(new Session("s1"), "rpc", {
			model,
			flags: { "stead-fast": true },
		});
		await pi.emit("session_start");
		const original = { model: model.id, max_tokens: 512, stream: true };
		const transformed = await pi.emitResult("before_provider_request", {
			type: "before_provider_request",
			payload: original,
		});
		expect(transformed).toEqual({
			model: model.id,
			max_tokens: 512,
			stream: true,
			speed: "fast",
		});
		expect(original).not.toHaveProperty("speed");

		for (const payload of [null, undefined, "raw", [1, 2]]) {
			expect(
				await pi.emitResult("before_provider_request", {
					type: "before_provider_request",
					payload,
				}),
			).toBeUndefined();
		}
	}

	// Flag off leaves payload untouched.
	const off = start(new Session("s1"), "rpc", {
		model: FABLE,
		flags: { "stead-fast": false },
	});
	await off.emit("session_start");
	expect(
		await off.emitResult("before_provider_request", {
			type: "before_provider_request",
			payload: { model: FABLE.id },
		}),
	).toBeUndefined();

	// Non-eligible models and gateways get nothing even when flagged.
	for (const { label, model } of OTHER_MODELS) {
		const pi = start(new Session("s1"), "rpc", {
			model,
			flags: { "stead-fast": true },
		});
		const reports = await pi.emit("session_start");
		expect(reports, label).toEqual([
			{ type: "session", id: "s1", version: "1.10.0" },
			{ type: "fast_mode", available: false, enabled: true },
		]);
		expect(
			await pi.emitResult("before_provider_request", {
				type: "before_provider_request",
				payload: { model: model?.id ?? "x" },
			}),
			label,
		).toBeUndefined();
	}
});

test("model_select reports fast mode availability from the selected model", async () => {
	const pi = start(new Session("s1"), "rpc", {
		model: FABLE,
		flags: { "stead-fast": true },
	});
	await pi.emit("session_start");
	for (const { label, model } of OTHER_MODELS) {
		const reports = await pi.emit("model_select", {
			type: "model_select",
			model,
		});
		expect(reports, label).toEqual([
			{ type: "fast_mode", available: false, enabled: true },
		]);
	}
	expect(
		await pi.emit("model_select", { type: "model_select", model: OPUS }),
	).toEqual([{ type: "fast_mode", available: true, enabled: true }]);
});

test("reports each reply's real speed from Anthropic usage.speed", async () => {
	const pi = start(new Session("s1"), "rpc", { model: OPUS });
	await pi.emit("session_start");

	// Speed from message_start only.
	await pi.emit("provider_stream_event", {
		type: "provider_stream_event",
		provider: "anthropic",
		api: "anthropic-messages",
		model: OPUS.id,
		data: { type: "message_start", message: { usage: { speed: "fast" } } },
	});
	await pi.emit("provider_stream_event", {
		type: "provider_stream_event",
		provider: "anthropic",
		api: "anthropic-messages",
		model: OPUS.id,
		data: { type: "message_delta", usage: { output_tokens: 10 } },
	});
	expect(
		await pi.emit("message_end", { message: { role: "assistant" } }),
	).toEqual([{ type: "speed", speed: "fast" }]);

	// Speed from message_delta overrides message_start.
	await pi.emit("provider_stream_event", {
		type: "provider_stream_event",
		provider: "anthropic",
		api: "anthropic-messages",
		model: OPUS.id,
		data: { type: "message_start", message: { usage: { speed: "fast" } } },
	});
	await pi.emit("provider_stream_event", {
		type: "provider_stream_event",
		provider: "anthropic",
		api: "anthropic-messages",
		model: OPUS.id,
		data: { type: "message_delta", usage: { speed: "standard" } },
	});
	expect(
		await pi.emit("message_end", { message: { role: "assistant" } }),
	).toEqual([{ type: "speed", speed: "standard" }]);

	// Does not leak into the next reply when usage.speed is absent.
	await pi.emit("provider_stream_event", {
		type: "provider_stream_event",
		provider: "anthropic",
		api: "anthropic-messages",
		model: OPUS.id,
		data: { type: "message_start", message: { usage: {} } },
	});
	expect(
		await pi.emit("message_end", { message: { role: "assistant" } }),
	).toEqual([]);

	// Non-Anthropic providers and gateways are ignored.
	await pi.emit("provider_stream_event", {
		type: "provider_stream_event",
		provider: "cliproxyapi",
		api: "anthropic-messages",
		model: OPUS.id,
		data: { type: "message_start", message: { usage: { speed: "fast" } } },
	});
	await pi.emit("provider_stream_event", {
		type: "provider_stream_event",
		provider: "openai",
		api: "openai-responses",
		model: "gpt-5",
		data: { type: "message_start", message: { usage: { speed: "fast" } } },
	});
	expect(
		await pi.emit("message_end", { message: { role: "assistant" } }),
	).toEqual([]);

	// Non-assistant messages do not emit or consume speed.
	await pi.emit("provider_stream_event", {
		type: "provider_stream_event",
		provider: "anthropic",
		api: "anthropic-messages",
		model: OPUS.id,
		data: { type: "message_start", message: { usage: { speed: "fast" } } },
	});
	expect(await pi.emit("message_end", { message: { role: "user" } })).toEqual(
		[],
	);
	expect(
		await pi.emit("message_end", { message: { role: "assistant" } }),
	).toEqual([{ type: "speed", speed: "fast" }]);

	// A new before_provider_request clears stale speed from an aborted stream.
	await pi.emit("provider_stream_event", {
		type: "provider_stream_event",
		provider: "anthropic",
		api: "anthropic-messages",
		model: OPUS.id,
		data: { type: "message_start", message: { usage: { speed: "fast" } } },
	});
	await pi.emitResult("before_provider_request", {
		type: "before_provider_request",
		payload: { model: OPUS.id },
	});
	expect(
		await pi.emit("message_end", { message: { role: "assistant" } }),
	).toEqual([]);

	// Errored and aborted replies still emit their real speed (for billed mid-stream usage), and
	// clear it for the next reply.
	for (const stopReason of ["error", "aborted"]) {
		await pi.emit("provider_stream_event", {
			type: "provider_stream_event",
			provider: "anthropic",
			api: "anthropic-messages",
			model: OPUS.id,
			data: {
				type: "message_start",
				message: { usage: { speed: "fast" } },
			},
		});
		expect(
			await pi.emit("message_end", {
				message: { role: "assistant", stopReason },
			}),
		).toEqual([{ type: "speed", speed: "fast" }]);
		expect(
			await pi.emit("message_end", {
				message: { role: "assistant", stopReason: "stop" },
			}),
		).toEqual([]);
	}

	// Unknown usage.speed values are ignored.
	await pi.emit("provider_stream_event", {
		type: "provider_stream_event",
		provider: "anthropic",
		api: "anthropic-messages",
		model: OPUS.id,
		data: { type: "message_start", message: { usage: { speed: "turbo" } } },
	});
	expect(
		await pi.emit("message_end", {
			message: { role: "assistant", stopReason: "stop" },
		}),
	).toEqual([]);
});

test("other modes leave fast mode reporting and requests alone", async () => {
	for (const mode of ["tui", "json", "print"] as const) {
		const pi = start(new Session("s1"), mode, {
			model: OPUS,
			flags: { "stead-fast": true },
		});
		expect(await pi.emit("session_start")).toEqual([]);
		expect(
			await pi.emit("model_select", { type: "model_select", model: FABLE }),
		).toEqual([]);
		expect(
			await pi.emitResult("before_provider_request", {
				type: "before_provider_request",
				payload: { model: OPUS.id },
			}),
		).toBeUndefined();
		await pi.emit("provider_stream_event", {
			type: "provider_stream_event",
			provider: "anthropic",
			api: "anthropic-messages",
			model: OPUS.id,
			data: { type: "message_start", message: { usage: { speed: "fast" } } },
		});
		expect(
			await pi.emit("message_end", { message: { role: "assistant" } }),
		).toEqual([]);
	}
});

// --- Stead MCP server injection -----------------------------------------------------------

test("registers Stead MCP server with direct exposure and 3-minute timeout in RPC mode", async () => {
	const pi = start(new Session("s1"), "rpc", {
		flags: {
			"stead-mcp": JSON.stringify({
				name: "stead",
				command: "/usr/local/bin/steady",
				args: ["mcp"],
				env: { EXTRA: "1" },
			}),
		},
	});
	expect(pi.flags.get("stead-mcp")).toEqual({
		description: "Inject Stead MCP server JSON (used by Stead)",
		type: "string",
	});
	expect(pi.mcpServers).toEqual([]);
	expect(await pi.emit("session_start")).toEqual([
		{ type: "session", id: "s1", version: "1.10.0" },
		{ type: "fast_mode", available: false, enabled: false },
	]);
	expect(pi.mcpServers).toEqual([
		{
			name: "stead",
			config: {
				command: "/usr/local/bin/steady",
				args: ["mcp"],
				env: { EXTRA: "1" },
				exposure: "direct",
				timeout: 180,
			},
		},
	]);
});

test("escapes literal $ and leading ! in Stead MCP env values for pi config resolution", async () => {
	const pi = start(new Session("s1"), "rpc", {
		flags: {
			"stead-mcp": JSON.stringify({
				name: "stead",
				command: "/usr/local/bin/steady",
				args: ["mcp"],
				env: {
					STEAD_HOLDER_SOCKET: `/tmp/$USER/\${STEAD_HOME}/h.sock`,
					LEADING_BANG: "!rm -rf /",
					BANG_AND_DOLLAR: `!$HOME/\${X}`,
					DOLLAR_BANG: "$!literal",
					PLAIN: "/var/run/stead/h.sock",
				},
			}),
		},
	});
	await pi.emit("session_start");
	expect(pi.mcpServers).toEqual([
		{
			name: "stead",
			config: {
				command: "/usr/local/bin/steady",
				args: ["mcp"],
				env: {
					STEAD_HOLDER_SOCKET: `/tmp/$$USER/$\${STEAD_HOME}/h.sock`,
					LEADING_BANG: "$!rm -rf /",
					BANG_AND_DOLLAR: `$!$$HOME/$\${X}`,
					DOLLAR_BANG: "$$!literal",
					PLAIN: "/var/run/stead/h.sock",
				},
				exposure: "direct",
				timeout: 180,
			},
		},
	]);
});

test("skips MCP registration when flag is absent or outside RPC mode", async () => {
	const noFlag = start(new Session("s1"), "rpc");
	await noFlag.emit("session_start");
	expect(noFlag.mcpServers).toEqual([]);

	for (const mode of ["tui", "json", "print"] as const) {
		const pi = start(new Session("s1"), mode, {
			flags: {
				"stead-mcp": JSON.stringify({
					name: "stead",
					command: "/usr/local/bin/steady",
					args: ["mcp"],
				}),
			},
		});
		expect(await pi.emit("session_start")).toEqual([]);
		expect(pi.mcpServers).toEqual([]);
	}
});

test("reports mcp_rejected when registerMcpServer is missing or throws", async () => {
	const missing = start(new Session("s1"), "rpc", {
		supportsMcp: false,
		flags: {
			"stead-mcp": JSON.stringify({
				name: "stead",
				command: "/usr/local/bin/steady",
				args: ["mcp"],
			}),
		},
	});
	expect(await missing.emit("session_start")).toEqual([
		{
			type: "mcp_rejected",
			server: "stead",
			reason: "This version of pi does not support registerMcpServer.",
		},
		{ type: "session", id: "s1", version: "1.10.0" },
		{ type: "fast_mode", available: false, enabled: false },
	]);

	const failing = start(new Session("s1"), "rpc", {
		registerMcpError: new Error("server disabled by policy"),
		flags: {
			"stead-mcp": JSON.stringify({
				name: "stead",
				command: "/usr/local/bin/steady",
				args: ["mcp"],
			}),
		},
	});
	expect(await failing.emit("session_start")).toEqual([
		{
			type: "mcp_rejected",
			server: "stead",
			reason: "server disabled by policy",
		},
		{ type: "session", id: "s1", version: "1.10.0" },
		{ type: "fast_mode", available: false, enabled: false },
	]);
});

// --- Stead instructions section -----------------------------------------------------------

test("adds stead section via systemPromptOptions.sections without returning systemPrompt", async () => {
	const text = "# Stead\n\nYou are running in Stead.";
	const pi = start(new Session("s1"), "rpc", {
		flags: { "stead-instructions": text },
	});
	expect(pi.flags.get("stead-instructions")).toEqual({
		description: "Stead's instructions section text (used by Stead)",
		type: "string",
	});
	await pi.emit("session_start");

	const event = {
		type: "before_agent_start",
		prompt: "hello",
		systemPrompt: "base prompt",
		systemPromptOptions: {
			sections: { addendum: "Profile --append-system-prompt text" } as Record<
				string,
				string
			>,
		},
	};
	const returned = await pi.emitResult("before_agent_start", event);
	expect(returned).toBeUndefined();
	expect(event.systemPrompt).toBe("base prompt");
	expect(event.systemPromptOptions.sections).toEqual({
		addendum: "Profile --append-system-prompt text",
		stead: text,
	});

	// Turning the flag off stops adding the section on the next session_start.
	pi.setFlag("stead-instructions", "");
	await pi.emit("session_start");
	const second = {
		type: "before_agent_start",
		prompt: "hi",
		systemPrompt: "base prompt",
		systemPromptOptions: {
			sections: { addendum: "Profile text" } as Record<string, string>,
		},
	};
	expect(await pi.emitResult("before_agent_start", second)).toBeUndefined();
	expect(second.systemPromptOptions.sections).toEqual({
		addendum: "Profile text",
	});
});

test("other modes and unset flag leave before_agent_start untouched", async () => {
	for (const mode of ["tui", "json", "print"] as const) {
		const pi = start(new Session("s1"), mode, {
			flags: { "stead-instructions": "# Stead" },
		});
		await pi.emit("session_start");
		const event = {
			type: "before_agent_start",
			prompt: "hi",
			systemPrompt: "base",
			systemPromptOptions: { sections: {} as Record<string, string> },
		};
		expect(await pi.emitResult("before_agent_start", event)).toBeUndefined();
		expect(event.systemPromptOptions.sections).toEqual({});
	}

	const unset = start(new Session("s1"), "rpc");
	await unset.emit("session_start");
	const event = {
		type: "before_agent_start",
		prompt: "hi",
		systemPrompt: "base",
		systemPromptOptions: { sections: {} as Record<string, string> },
	};
	expect(await unset.emitResult("before_agent_start", event)).toBeUndefined();
	expect(event.systemPromptOptions.sections).toEqual({});
});
