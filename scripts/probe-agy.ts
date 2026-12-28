#!/usr/bin/env bun
import { type ChildProcessWithoutNullStreams, spawn } from "node:child_process";
import {
	chmodSync,
	existsSync,
	mkdirSync,
	mkdtempSync,
	readdirSync,
	readFileSync,
	realpathSync,
	rmSync,
	writeFileSync,
} from "node:fs";
import { copyFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

export type ProbePart =
	| { text: string }
	| { thought: string }
	| { toolCall: { name: string; args?: Record<string, unknown> } }
	| { delayMs: number }
	| { usage: Record<string, number> };

export interface ProbeReply {
	/**
	 * Answers only the conversation whose first message holds this, which is a
	 * Subagent's prompt. Without it, the reply is for any other conversation.
	 */
	to?: string;
	text?: string;
	parts?: ProbePart[];
	error?: { code: number; message: string; status?: string };
	delayMs?: number;
	finishReason?: string;
}

export interface ProbeMessage {
	method: string;
	params?: Record<string, unknown>;
	/** Shorthand for the text block of a `session/prompt`. */
	text?: string;
	/** `idle` (the default), `sent`, `wake` or `request:<n>`. */
	on?: string;
	delayMs?: number;
}

const isObject = (value: unknown): value is Record<string, unknown> =>
	value !== null && typeof value === "object" && !Array.isArray(value);

const isDelay = (value: unknown): boolean =>
	typeof value === "number" && Number.isFinite(value) && value >= 0;

/** A JSON array, or one JSON value per line. */
function parseList(raw: string): unknown[] {
	const trimmed = raw.trim();
	if (trimmed.startsWith("[")) return JSON.parse(trimmed) as unknown[];
	return trimmed
		.split(/\r?\n/)
		.filter((line) => line.trim() !== "")
		.map((line) => JSON.parse(line) as unknown);
}

function checkKeys(
	value: unknown,
	allowed: string[],
	where: string,
): Record<string, unknown> {
	if (!isObject(value)) throw new Error(`${where} must be a JSON object`);
	const unknown = Object.keys(value).find((key) => !allowed.includes(key));
	if (unknown !== undefined) {
		throw new Error(`${where} has an unknown key "${unknown}"`);
	}
	return value;
}

const PART_CHECKS: Record<string, (value: unknown) => boolean> = {
	text: (value) => typeof value === "string",
	thought: (value) => typeof value === "string",
	toolCall: (value) =>
		isObject(value) &&
		typeof value.name === "string" &&
		value.name !== "" &&
		(value.args === undefined || isObject(value.args)),
	delayMs: isDelay,
	usage: isObject,
};

function checkPart(value: unknown, where: string): void {
	const part = checkKeys(value, Object.keys(PART_CHECKS), where);
	const [key, ...rest] = Object.keys(part);
	if (key === undefined || rest.length > 0) {
		throw new Error(`${where} must have exactly one key`);
	}
	if (!PART_CHECKS[key]?.(part[key])) {
		throw new Error(`${where} has an invalid "${key}"`);
	}
}

function checkReply(value: unknown, index: number): ProbeReply {
	const where = `Reply #${index + 1}`;
	const reply = checkKeys(
		value,
		["to", "text", "parts", "error", "delayMs", "finishReason"],
		where,
	);
	const bodies = ["text", "parts", "error"].filter((key) => key in reply);
	if (bodies.length !== 1) {
		throw new Error(`${where} needs one of "text", "parts" or "error"`);
	}
	if ("to" in reply && (typeof reply.to !== "string" || reply.to === "")) {
		throw new Error(`${where}: "to" must be a non-empty string`);
	}
	if ("text" in reply && typeof reply.text !== "string") {
		throw new Error(`${where}: "text" must be a string`);
	}
	if ("parts" in reply) {
		if (!Array.isArray(reply.parts)) {
			throw new Error(`${where}: "parts" must be an array`);
		}
		reply.parts.forEach((part, i) => {
			checkPart(part, `${where}, part #${i + 1}`);
		});
	}
	if ("error" in reply) {
		const error = checkKeys(
			reply.error,
			["code", "message", "status"],
			`${where}: "error"`,
		);
		const { code } = error;
		if (typeof code !== "number" || code < 400 || code > 599) {
			throw new Error(`${where}: "error.code" must be an HTTP error status`);
		}
		if (typeof error.message !== "string") {
			throw new Error(`${where}: "error.message" must be a string`);
		}
	}
	if ("delayMs" in reply && !isDelay(reply.delayMs)) {
		throw new Error(`${where}: "delayMs" must be a non-negative number`);
	}
	if ("finishReason" in reply && typeof reply.finishReason !== "string") {
		throw new Error(`${where}: "finishReason" must be a string`);
	}
	return reply as ProbeReply;
}

/** Parses the script of model replies. */
export function parseReplies(raw: string): ProbeReply[] {
	return parseList(raw).map(checkReply);
}

const TRIGGER = /^(idle|sent|wake|request:[1-9]\d*)$/;

function checkMessage(value: unknown, index: number): ProbeMessage {
	const where = `Message #${index + 1}`;
	const message = checkKeys(
		value,
		["method", "params", "text", "on", "delayMs"],
		where,
	);
	const { method, params, text, on, delayMs } = message;
	if (typeof method !== "string" || method === "") {
		throw new Error(`${where} needs a "method"`);
	}
	if (params !== undefined && !isObject(params)) {
		throw new Error(`${where}: "params" must be an object`);
	}
	if (text !== undefined) {
		if (typeof text !== "string" || method !== "session/prompt") {
			throw new Error(`${where}: "text" is a string, for session/prompt only`);
		}
	} else if (method === "session/prompt" && params?.prompt === undefined) {
		throw new Error(`${where}: session/prompt needs "text" or "params.prompt"`);
	}
	if (on !== undefined && (typeof on !== "string" || !TRIGGER.test(on))) {
		throw new Error(`${where}: "on" is idle, sent, wake or request:<n>`);
	}
	if (delayMs !== undefined && !isDelay(delayMs)) {
		throw new Error(`${where}: "delayMs" must be a non-negative number`);
	}
	return message as unknown as ProbeMessage;
}

/** Parses the timed list of ACP client messages. */
export function parseMessages(raw: string): ProbeMessage[] {
	return parseList(raw).map(checkMessage);
}

export interface ModelRequest {
	seq: number;
	/** `title` is a request without `tools`, which takes no scripted reply. */
	kind: "main" | "title" | "other";
	method: string;
	path: string;
	/** The id of the conversation that asked, from its system prompt. */
	conversation: string | null;
	/** The index of the scripted reply that answered it. */
	reply: number | null;
	status: number;
	body: unknown;
}

export type ModelEvent = "request" | "done" | "aborted";

export interface FakeGeminiServer {
	url: string;
	requests: ModelRequest[];
	/** Requests whose reply is still being sent. */
	inFlight: () => number;
	stop: () => void;
}

const sleepUnlessAborted = (ms: number, signal: AbortSignal): Promise<void> =>
	new Promise((resolve) => {
		if (signal.aborted) return resolve();
		const done = (): void => {
			clearTimeout(timer);
			signal.removeEventListener("abort", done);
			resolve();
		};
		const timer = setTimeout(done, ms);
		signal.addEventListener("abort", done);
	});

function sseChunk(
	seq: number,
	parts: unknown[],
	extra: { finishReason?: string; usageMetadata?: unknown } = {},
): Uint8Array {
	const { finishReason, usageMetadata } = extra;
	return new TextEncoder().encode(
		`data: ${JSON.stringify({
			candidates: [
				{ content: { role: "model", parts }, index: 0, finishReason },
			],
			usageMetadata,
			modelVersion: "probe",
			responseId: `probe-${seq}`,
		})}\r\n\r\n`,
	);
}

const textOf = (content: unknown): string =>
	isObject(content) && Array.isArray(content.parts)
		? content.parts
				.map((part) => (isObject(part) ? String(part.text ?? "") : ""))
				.join("")
		: "";

/** Which conversation a request is from, and the message that started it. */
function conversationOf(body: Record<string, unknown>): {
	id: string | null;
	task: string;
} {
	const system = textOf(body.systemInstruction);
	const contents = Array.isArray(body.contents) ? body.contents : [];
	return {
		id: system.match(/^Conversation ID: (\S+)$/m)?.[1] ?? null,
		task: textOf(contents[0]),
	};
}

/** Replaces each `{{id:<text>}}` in the strings of `parts`. */
function fillIds(
	parts: ProbePart[],
	idOf: (task: string) => string,
): ProbePart[] {
	return JSON.parse(JSON.stringify(parts), (_, value: unknown) =>
		typeof value === "string"
			? value.replace(/\{\{id:(.+?)\}\}/g, (_match, task) => idOf(task))
			: value,
	) as ProbePart[];
}

/**
 * Starts a localhost server answering Gemini's `streamGenerateContent` with
 * SSE from `replies`, one reply per request that offers tools. Each reply goes
 * to the conversation its `to` names, in the order they are given.
 */
export function startFakeGeminiServer(
	replies: ProbeReply[],
	onEvent?: (request: ModelRequest, event: ModelEvent) => void,
): FakeGeminiServer {
	const requests: ModelRequest[] = [];
	const open = new Set<AbortController>();
	const used = new Set<number>();
	/** The first message of each conversation seen, by its id. */
	const tasks = new Map<string, string>();
	const idOf = (text: string): string => {
		for (const [id, task] of tasks) if (task.includes(text)) return id;
		throw new Error(`probe-agy: no conversation for {{id:${text}}}`);
	};

	/** The next unused reply for the conversation that `task` started. */
	const nextReply = (task: string): number | null => {
		const names = replies.flatMap(({ to }) =>
			to !== undefined && task.includes(to) ? [to] : [],
		);
		const index = replies.findIndex(
			({ to }, i) =>
				!used.has(i) &&
				(names.length > 0 ? names.includes(to ?? "") : to === undefined),
		);
		if (index < 0) return null;
		used.add(index);
		return index;
	};

	const server = Bun.serve({
		hostname: "127.0.0.1",
		port: 0,
		// A scripted delay can be longer than Bun's default of 10 seconds.
		idleTimeout: 0,
		async fetch(req) {
			const url = new URL(req.url);
			const body: unknown = await req.json().catch(() => undefined);
			let kind: ModelRequest["kind"] = "other";
			if (
				req.method === "POST" &&
				url.pathname.endsWith(":streamGenerateContent") &&
				isObject(body)
			) {
				const tools = Array.isArray(body.tools) ? body.tools : [];
				kind = tools.length > 0 ? "main" : "title";
			}

			let reply: ProbeReply = { text: "Probe session" };
			let index: number | null = null;
			let conversation: string | null = null;
			if (kind === "main" && isObject(body)) {
				const { id, task } = conversationOf(body);
				conversation = id;
				if (id !== null && !tasks.has(id)) tasks.set(id, task);
				index = nextReply(task);
				reply = (index === null ? undefined : replies[index]) ?? {
					text: "done",
				};
			}

			const seq = requests.length + 1;
			const request: ModelRequest = {
				seq,
				kind,
				conversation,
				method: req.method,
				path: `${url.pathname}${url.search}`,
				reply: index,
				status: kind === "other" ? 404 : (reply.error?.code ?? 200),
				body,
			};
			requests.push(request);
			onEvent?.(request, "request");
			if (kind === "other") {
				return Response.json(
					{ error: { code: 404, message: "no such route" } },
					{ status: 404 },
				);
			}

			const controller = new AbortController();
			const { signal } = controller;
			open.add(controller);
			const finish = (event: ModelEvent): void => {
				if (!open.delete(controller)) return;
				if (event === "aborted") controller.abort();
				onEvent?.(request, event);
			};
			req.signal.addEventListener("abort", () => finish("aborted"));

			await sleepUnlessAborted(reply.delayMs ?? 0, signal);
			if (reply.error) {
				finish("done");
				return Response.json(
					{ error: { status: "UNKNOWN", ...reply.error } },
					{ status: reply.error.code },
				);
			}

			let parts: ProbePart[];
			try {
				parts = fillIds(reply.parts ?? [{ text: reply.text ?? "" }], idOf);
			} catch (error) {
				const { message } = error as Error;
				request.status = 400;
				finish("done");
				return Response.json(
					{ error: { status: "INVALID_ARGUMENT", code: 400, message } },
					{ status: 400 },
				);
			}
			const stream = new ReadableStream<Uint8Array>({
				async start(out) {
					for (const part of parts) {
						if ("delayMs" in part) {
							await sleepUnlessAborted(part.delayMs, signal);
						}
						if (signal.aborted) return;
						if ("text" in part) {
							out.enqueue(sseChunk(seq, [{ text: part.text }]));
						} else if ("thought" in part) {
							out.enqueue(
								sseChunk(seq, [{ text: part.thought, thought: true }]),
							);
						} else if ("toolCall" in part) {
							const { name, args = {} } = part.toolCall;
							out.enqueue(sseChunk(seq, [{ functionCall: { name, args } }]));
						} else if ("usage" in part) {
							out.enqueue(sseChunk(seq, [], { usageMetadata: part.usage }));
						}
					}
					// The counts differ between requests: agy skips a `usage_update`
					// whose total didn't change.
					out.enqueue(
						sseChunk(seq, [], {
							finishReason: reply.finishReason ?? "STOP",
							usageMetadata: {
								promptTokenCount: 100 * seq,
								candidatesTokenCount: 5,
								totalTokenCount: 100 * seq + 5,
							},
						}),
					);
					out.close();
					finish("done");
				},
				cancel: () => finish("aborted"),
			});
			return new Response(stream, {
				headers: { "content-type": "text/event-stream" },
			});
		},
	});

	return {
		url: `http://127.0.0.1:${server.port}`,
		requests,
		inFlight: () => open.size,
		stop: () => {
			for (const controller of open) controller.abort();
			open.clear();
			server.stop(true);
		},
	};
}

interface ProcessInfo {
	pid: number;
	ppid: number;
	pgid: number;
	/** Tells a process from a later one with the same pid. */
	key: string;
	/** Whether its environment names the probe's temporary directory. */
	marked: boolean;
}

function listLinuxProcesses(marker: string): ProcessInfo[] {
	return readdirSync("/proc").flatMap((name) => {
		if (!/^\d+$/.test(name)) return [];
		try {
			const stat = readFileSync(`/proc/${name}/stat`, "utf8");
			// The command, in parentheses, can itself hold spaces.
			const fields = stat.slice(stat.lastIndexOf(")") + 2).split(" ");
			const [state, ppid, pgid] = fields;
			if (state === "Z") return [];
			let marked = false;
			try {
				marked = readFileSync(`/proc/${name}/environ`).includes(marker);
			} catch {
				// Another user's process, which this probe did not start.
			}
			const pid = Number(name);
			return [
				{
					pid,
					ppid: Number(ppid),
					pgid: Number(pgid),
					key: `${pid} ${fields[19]}`,
					marked,
				},
			];
		} catch {
			return []; // It ended while we were reading it.
		}
	});
}

/** For macOS, where `-E` appends each process's environment to its command. */
function listPsProcesses(marker: string): ProcessInfo[] {
	const ps = Bun.spawnSync(
		["ps", "-A", "-E", "-ww", "-o", "pid=,ppid=,pgid=,state=,lstart=,command="],
		{ env: { ...process.env, LC_ALL: "C" } },
	);
	return ps.stdout
		.toString()
		.split("\n")
		.flatMap((line) => {
			const match = line.match(
				/^\s*(\d+)\s+(\d+)\s+(\d+)\s+(\S+)\s+((?:\S+\s+){5})(.*)$/,
			);
			if (!match) return [];
			const [, pid, ppid, pgid, state = "", started, command = ""] = match;
			if (state.startsWith("Z")) return [];
			return [
				{
					pid: Number(pid),
					ppid: Number(ppid),
					pgid: Number(pgid),
					key: `${pid} ${started}`,
					marked: command.includes(marker),
				},
			];
		});
}

/**
 * Finds every process the probe started. agy gives each command a session of
 * its own, so no single process group holds them: this follows the marked
 * environment, the process tree and the groups those processes lead, and
 * remembers what it saw for when a parent has gone.
 */
function processTracker(marker: string) {
	const known = new Set<string>();
	const scan = (roots: number[] = []): number[] => {
		const all =
			process.platform === "linux"
				? listLinuxProcesses(marker)
				: listPsProcesses(marker);
		const found = new Set(
			all
				.filter((p) => p.marked || known.has(p.key) || roots.includes(p.pid))
				.map((p) => p.pid),
		);
		let size = -1;
		while (size !== found.size) {
			size = found.size;
			for (const p of all) {
				if (found.has(p.ppid) || found.has(p.pgid)) found.add(p.pid);
			}
		}
		found.delete(process.pid);
		for (const p of all) if (found.has(p.pid)) known.add(p.key);
		return [...found];
	};
	return { scan };
}

const SHUTDOWN_GRACE_MS = 2_000;

const isAlive = (child: ChildProcessWithoutNullStreams): boolean =>
	child.exitCode === null && child.signalCode === null;

/** Closes agy's input, then kills whatever it started that is still running. */
async function stopProcesses(
	tracker: ReturnType<typeof processTracker>,
	child: ChildProcessWithoutNullStreams,
): Promise<void> {
	const roots = (): number[] =>
		child.pid !== undefined && isAlive(child) ? [child.pid] : [];
	tracker.scan(roots());
	child.stdin.end();
	const deadline = Date.now() + SHUTDOWN_GRACE_MS;
	while (isAlive(child) && Date.now() < deadline) await Bun.sleep(10);

	let left: number[] = [];
	for (let attempt = 0; attempt < 40; attempt++) {
		left = tracker.scan(roots());
		if (left.length === 0) return;
		for (const pid of left) {
			try {
				process.kill(pid, "SIGKILL");
			} catch {
				// It ended by itself.
			}
		}
		await Bun.sleep(50);
	}
	console.error(`probe-agy: processes still running: ${left.join(", ")}`);
}

export interface WireLine {
	/** Milliseconds since the probe started. */
	ms: number;
	/** A message sent to agy. */
	stdin?: unknown;
	/** A message agy sent. */
	stdout?: unknown;
	/** A line on agy's stdout that is not JSON. */
	stdoutText?: string;
	/** What the fake model server saw. */
	model?: Pick<
		ModelRequest,
		"seq" | "kind" | "conversation" | "reply" | "status"
	> & {
		event: ModelEvent;
	};
}

export interface ProbeOptions {
	agyBin: string;
	replies: ProbeReply[];
	messages: ProbeMessage[];
	cwd?: string;
	/** More arguments for `agy acp`. */
	extraArgs?: string[];
	timeoutMs?: number;
	/** How long agy must be quiet before the probe ends. */
	idleMs?: number;
	keepHome?: boolean;
	signal?: AbortSignal;
}

export type ProbeEnd = "done" | "timeout" | "signal" | "agy-exited" | "refused";

export interface ProbeResult {
	ended: ProbeEnd;
	exitCode: number;
	version: string;
	rootDir: string;
	wire: WireLine[];
	requests: ModelRequest[];
	/** Each conversation's `transcript_full.jsonl`, by its id. */
	transcripts: Record<string, string>;
	stderr: string;
	unsent: ProbeMessage[];
}

const DEFAULT_TIMEOUT_MS = 60_000;
const DEFAULT_IDLE_MS = 3_000;
const TICK_MS = 10;
const SCAN_EVERY_MS = 500;
const EXIT_DRAIN_MS = 200;
const PASSTHROUGH_ENV_KEYS = ["PATH", "LANG", "LC_ALL", "LC_CTYPE"];

// What Stead sends, so that agy behaves as it does under Stead.
const HANDSHAKE: ProbeMessage[] = [
	{
		method: "initialize",
		params: {
			protocolVersion: 1,
			clientCapabilities: {
				fs: { readTextFile: false, writeTextFile: false },
				terminal: false,
				subagents: {},
				plan: {},
				auth: { terminal: false },
				elicitation: { form: {} },
			},
			clientInfo: { name: "probe-agy", version: "0.0.0" },
		},
	},
	{ method: "session/new" },
];

/** Writes the throwaway `HOME` that `docs/agents/harness-sources.md` describes. */
function createHome(rootDir: string): void {
	const settingsDir = join(rootDir, "home", ".gemini", "antigravity-cli");
	mkdirSync(settingsDir, { recursive: true });
	mkdirSync(join(rootDir, "tmp"));
	mkdirSync(join(rootDir, "work"));
	writeFileSync(
		join(settingsDir, "settings.json"),
		JSON.stringify({
			modelProvider: "gemini",
			auth: { type: "gemini-api-key" },
		}),
	);
}

function isolatedEnv(rootDir: string, baseUrl: string): Record<string, string> {
	const env: Record<string, string> = {};
	for (const key of PASSTHROUGH_ENV_KEYS) {
		const value = process.env[key];
		if (value !== undefined) env[key] = value;
	}
	env.HOME = join(rootDir, "home");
	env.TMPDIR = join(rootDir, "tmp");
	env.AGY_CLI_DISABLE_AUTO_UPDATE = "true";
	env.GEMINI_API_KEY = "dummy";
	env.GOOGLE_GEMINI_BASE_URL = baseUrl;
	return env;
}

function readTranscripts(rootDir: string): Record<string, string> {
	const brain = join(rootDir, "home", ".gemini", "antigravity-cli", "brain");
	const transcripts: Record<string, string> = {};
	if (!existsSync(brain)) return transcripts;
	for (const id of readdirSync(brain).sort()) {
		const logs = join(brain, id, ".system_generated", "logs");
		const transcript = join(logs, "transcript_full.jsonl");
		if (existsSync(transcript)) {
			transcripts[id] = readFileSync(transcript, "utf8");
		}
	}
	return transcripts;
}

/** The answer to a request agy makes of its client. */
function answer(method: string, params: unknown): Record<string, unknown> {
	if (method === "session/request_permission" && isObject(params)) {
		const options = (params.options ?? []) as Array<Record<string, string>>;
		const allow = options.find((option) => option.kind === "allow_once");
		return {
			result: {
				outcome: allow
					? { outcome: "selected", optionId: allow.optionId }
					: { outcome: "cancelled" },
			},
		};
	}
	if (method === "elicitation/create") return { result: { action: "cancel" } };
	return { error: { code: -32601, message: "probe-agy has no such method" } };
}

/**
 * Runs a copy of agy against a fake Gemini server inside a temporary
 * directory, sends it the ACP messages, and returns everything both sides
 * said. Leaves no process or file behind.
 */
export async function runProbe(options: ProbeOptions): Promise<ProbeResult> {
	const startedAt = performance.now();
	const now = (): number => Math.round(performance.now() - startedAt);
	const deadline = options.timeoutMs ?? DEFAULT_TIMEOUT_MS;
	const rootDir = realpathSync(mkdtempSync(join(tmpdir(), "probe-agy-")));
	const tracker = processTracker(rootDir);

	const wire: WireLine[] = [];
	const queue = [...HANDSHAKE, ...options.messages];
	const awaiting = new Map<number, string>();
	const openTools = new Set<string>();
	const closedTools = new Set<string>();
	let lastActivity = 0;
	let nextId = 0;
	let sessionId: string | undefined;
	let mainRequests = 0;
	let promptsAnswered = 0;
	let woke = false;
	let refused = false;
	let stderr = "";
	let server: FakeGeminiServer | undefined;
	let child: ChildProcessWithoutNullStreams | undefined;

	const interrupted = (): ProbeEnd | undefined => {
		if (options.signal?.aborted) return "signal";
		return now() >= deadline ? "timeout" : undefined;
	};

	try {
		createHome(rootDir);
		const cwd = options.cwd ? realpathSync(options.cwd) : join(rootDir, "work");
		const binary = join(rootDir, "agy");
		await copyFile(resolve(options.agyBin), binary);
		chmodSync(binary, 0o755);

		server = startFakeGeminiServer(options.replies, (request, event) => {
			const { seq, kind, conversation, reply, status } = request;
			lastActivity = now();
			wire.push({
				ms: lastActivity,
				model: { seq, kind, conversation, reply, status, event },
			});
			if (kind !== "main" || event !== "request") return;
			mainRequests++;
			const prompting = [...awaiting.values()].includes("session/prompt");
			if (!prompting && promptsAnswered > 0) woke = true;
		});
		const env = isolatedEnv(rootDir, server.url);

		const start = (args: string[]): ChildProcessWithoutNullStreams => {
			// A group of its own, so that Ctrl-C reaches only the probe.
			const proc = spawn(binary, args, { cwd, env, detached: true });
			proc.on("error", (error) => {
				stderr += `${error.message}\n`;
			});
			proc.stdin.on("error", () => {});
			proc.stderr.on("data", (data) => {
				stderr += String(data);
			});
			return proc;
		};

		let version = "";
		const versionRun = start(["--version"]);
		child = versionRun;
		let closed = false;
		versionRun.stdout.on("data", (data) => {
			version += String(data);
		});
		versionRun.on("close", () => {
			closed = true;
		});
		while (!closed && !interrupted()) await Bun.sleep(TICK_MS);
		version = version.trim();
		await stopProcesses(tracker, versionRun);

		const send = (message: Record<string, unknown>): void => {
			const line = { jsonrpc: "2.0", ...message };
			lastActivity = now();
			wire.push({ ms: lastActivity, stdin: line });
			child?.stdin.write(`${JSON.stringify(line)}\n`);
		};

		const sendMessage = ({ method, params, text }: ProbeMessage): void => {
			const full: Record<string, unknown> = {
				...(method === "session/new" && { cwd, mcpServers: [] }),
				...(method.startsWith("session/") &&
					method !== "session/new" && { sessionId }),
				...(text !== undefined && { prompt: [{ type: "text", text }] }),
				...params,
			};
			const notification =
				method === "session/cancel" || method.startsWith("$/");
			if (notification) {
				send({ method, params: full });
				return;
			}
			const id = nextId++;
			awaiting.set(id, method);
			send({ id, method, params: full });
		};

		const receive = (text: string): void => {
			lastActivity = now();
			let message: unknown;
			try {
				message = JSON.parse(text);
			} catch {
				wire.push({ ms: lastActivity, stdoutText: text });
				return;
			}
			wire.push({ ms: lastActivity, stdout: message });
			if (!isObject(message)) return;
			const { id, method, params, result, error } = message;
			if (typeof method === "string") {
				if (id !== undefined) send({ id, ...answer(method, params) });
				const update = isObject(params) ? params.update : undefined;
				if (!isObject(update)) return;
				const { toolCallId, status } = update;
				if (typeof toolCallId !== "string" || closedTools.has(toolCallId)) {
					return;
				}
				if (status === "completed" || status === "failed") {
					openTools.delete(toolCallId);
					closedTools.add(toolCallId);
				} else {
					openTools.add(toolCallId);
				}
				return;
			}
			const answered = typeof id === "number" ? awaiting.get(id) : undefined;
			if (answered === undefined) return;
			awaiting.delete(id as number);
			if (answered === "session/prompt") promptsAnswered++;
			if (answered === "session/new" && isObject(result)) {
				sessionId = result.sessionId as string;
			}
			if (error && (answered === "initialize" || answered === "session/new")) {
				refused = true;
			}
		};

		const isReady = (on = "idle"): boolean => {
			if (on === "sent") return true;
			if (on === "wake") return woke;
			if (on === "idle") return awaiting.size === 0;
			return mainRequests >= Number(on.slice("request:".length));
		};

		let ended = interrupted();
		let exited = false;
		if (!ended) {
			const agy = start([
				"acp",
				"--process-per-session",
				...(options.extraArgs ?? []),
			]);
			child = agy;
			let buffered = "";
			agy.stdout.setEncoding("utf8");
			agy.stdout.on("data", (data: string) => {
				const lines = (buffered + data).split("\n");
				buffered = lines.pop() ?? "";
				for (const line of lines) if (line.trim() !== "") receive(line);
			});
			// Not `close` alone, which waits for every command that holds agy's output.
			// The delay lets what agy wrote last arrive.
			agy.on("exit", () => {
				setTimeout(() => {
					exited = true;
				}, EXIT_DRAIN_MS);
			});
		}

		let triggeredAt: number | undefined;
		let scannedAt = 0;
		while (!ended) {
			const next = queue[0];
			const handshaking = queue.length > options.messages.length;
			if (interrupted()) {
				ended = interrupted();
			} else if (refused) {
				ended = "refused";
			} else if (exited) {
				ended = "agy-exited";
			} else if (next) {
				if (
					(handshaking || sessionId !== undefined) &&
					(triggeredAt !== undefined || isReady(next.on))
				) {
					triggeredAt ??= now();
					if (now() - triggeredAt >= (next.delayMs ?? 0)) {
						queue.shift();
						triggeredAt = undefined;
						sendMessage(next);
					}
				}
			} else if (
				awaiting.size === 0 &&
				openTools.size === 0 &&
				server.inFlight() === 0 &&
				now() - lastActivity >= (options.idleMs ?? DEFAULT_IDLE_MS)
			) {
				ended = "done";
			}
			if (child?.pid !== undefined && now() - scannedAt >= SCAN_EVERY_MS) {
				scannedAt = now();
				tracker.scan(isAlive(child) ? [child.pid] : []);
			}
			if (!ended) await Bun.sleep(TICK_MS);
		}

		const exitCodes: Record<ProbeEnd, number> = {
			done: 0,
			timeout: 124,
			signal: options.signal?.reason === "SIGINT" ? 130 : 143,
			"agy-exited": child?.exitCode || 1,
			refused: 1,
		};
		if (child) await stopProcesses(tracker, child);
		child = undefined;
		return {
			ended,
			exitCode: exitCodes[ended],
			version,
			rootDir,
			wire,
			requests: server.requests,
			transcripts: readTranscripts(rootDir),
			stderr,
			unsent: queue.slice(Math.max(0, queue.length - options.messages.length)),
		};
	} finally {
		if (child) await stopProcesses(tracker, child);
		server?.stop();
		const leftover = options.keepHome ? join(rootDir, "agy") : rootDir;
		rmSync(leftover, { recursive: true, force: true, maxRetries: 3 });
	}
}

// agy refuses a call without `toolSummary`.
const runCommand = (args: Record<string, unknown>): ProbeReply => ({
	parts: [
		{
			toolCall: {
				name: "run_command",
				args: { toolSummary: "Probe", ...args },
			},
		},
	],
});

const daemon = (CommandLine: string): ProbeReply =>
	runCommand({ CommandLine, IsDaemon: true, WaitMsBeforeAsync: 500 });

// A daemon that ends and so wakes agy, one that doesn't, and the Turn's end.
const LAUNCH: ProbeReply[] = [
	daemon("sleep 2 && echo WAKE"),
	daemon("sleep 300"),
	{ text: "Launched." },
];

const CANCEL_DURING_WAKE: ProbeMessage[] = [
	{ method: "session/prompt", text: "Start the daemons." },
	{ method: "session/cancel", on: "wake", delayMs: 2_000 },
];

// The nested scenarios: the session's own agent, the root, starts a child, which
// starts a nested Subagent. The words in capitals tell each conversation apart, for `to` and
// `{{id:…}}`. `docs/agents/harness-quirks.md` records what agy 1.6.4 does.
const callTool = (name: string, args: Record<string, unknown>): ProbeReply => ({
	parts: [{ toolCall: { name, args } }],
});

const invoke = (task: string): ProbeReply =>
	callTool("invoke_subagent", { TypeName: "self", Role: task, Prompt: task });

const sendTo = (task: string, Message: string): ProbeReply =>
	callTool("send_message", { Recipient: `{{id:${task}}}`, Message });

const killOf = (task: string): ProbeReply =>
	callTool("manage_subagents", {
		Action: "kill",
		ConversationIds: [`{{id:${task}}}`],
	});

const to = (task: string, ...replies: ProbeReply[]): ProbeReply[] =>
	replies.map((reply) => ({ to: task, ...reply }));

const texts = (...all: string[]): ProbeReply[] => all.map((text) => ({ text }));

/** Long enough that the request is still open when it is stopped. */
const busy = (text: string): ProbeReply => ({ delayMs: 60_000, text });

/** Long enough for the Subagents to reach where the script needs them. */
const later = (reply: ProbeReply): ProbeReply => ({ delayMs: 5_000, ...reply });

const CHILD_STARTS_NESTED = to(
	"CHILD-TASK",
	invoke("NESTED-TASK"),
	...texts("Waiting."),
);

const ROOT_PROMPT: ProbeMessage = {
	method: "session/prompt",
	text: "ROOT-TASK",
};

// The nested Subagent is at work when the root agent kills. Then the root agent
// messages it and the child.
const killScenario = (...kills: ProbeReply[]) => ({
	replies: [
		invoke("CHILD-TASK"),
		...kills,
		sendTo("NESTED-TASK", "PING-NESTED"),
		sendTo("CHILD-TASK", "PING-CHILD"),
		...texts("Done."),
		...CHILD_STARTS_NESTED,
		...to("NESTED-TASK", busy("Too late.")),
	],
	messages: [ROOT_PROMPT],
});

const cancelAt = (request: number): ProbeMessage[] => [
	ROOT_PROMPT,
	{ method: "session/cancel", on: `request:${request}`, delayMs: 1_000 },
	{ method: "session/prompt", text: "Go on.", delayMs: 1_000 },
];

const NESTED_SCENARIOS = {
	// The nested Subagent answers the root agent's message with plain text, and
	// then with a message of its own.
	"nested-message": {
		replies: [
			invoke("CHILD-TASK"),
			...texts("Waiting.", "The child is done."),
			sendTo("NESTED-TASK", "FOLLOWUP"),
			...texts("Waiting.", "The child is done."),
			sendTo("NESTED-TASK", "ANSWER-ME"),
			...texts("Waiting."),
			...CHILD_STARTS_NESTED,
			...to("CHILD-TASK", ...texts("CHILD-1", "CHILD-2", "CHILD-3")),
			...to(
				"NESTED-TASK",
				{ delayMs: 2_000, text: "NESTED-1" },
				{ delayMs: 2_000, text: "NESTED-2" },
				sendTo("ROOT-TASK", "NESTED-TO-ROOT"),
				...texts("NESTED-3"),
			),
		],
		messages: [
			ROOT_PROMPT,
			{ method: "session/prompt", text: "Message it.", delayMs: 1_000 },
			{ method: "session/prompt", text: "Ask it.", delayMs: 1_000 },
		],
	},
	// agy refuses the first kill, which names the nested Subagent.
	"nested-kill": killScenario(
		later(killOf("NESTED-TASK")),
		killOf("CHILD-TASK"),
	),
	"nested-kill-all": killScenario(
		later(callTool("manage_subagents", { Action: "kill_all" })),
	),
	// The nested Subagent has answered before its parent is killed.
	"nested-kill-finished": {
		replies: [
			invoke("CHILD-TASK"),
			later(killOf("CHILD-TASK")),
			sendTo("NESTED-TASK", "PING-NESTED"),
			later({ text: "Done." }),
			...CHILD_STARTS_NESTED,
			...to("NESTED-TASK", ...texts("NESTED-1", "NESTED-2")),
		],
		messages: [ROOT_PROMPT],
	},
	// The cancel stops every conversation, the nested Subagent with one of its
	// own. Then the root agent messages the nested one, the child, which messages
	// it too, and the nested one again.
	"nested-cancel": {
		replies: [
			invoke("CHILD-TASK"),
			busy("Too late."),
			sendTo("NESTED-TASK", "PING-HELD"),
			sendTo("CHILD-TASK", "PING-CHILD"),
			{ delayMs: 10_000, ...sendTo("NESTED-TASK", "PING-AFTER") },
			later({ text: "Done." }),
			...CHILD_STARTS_NESTED,
			...to(
				"CHILD-TASK",
				// Late enough to show that starting the child again delivers nothing.
				later(sendTo("NESTED-TASK", "PING-FROM-PARENT")),
				...texts("Sent."),
			),
			...to(
				"NESTED-TASK",
				invoke("DEEP-TASK"),
				...texts("Waiting.", "NESTED-1", "NESTED-2"),
			),
			...to("DEEP-TASK", busy("Too late.")),
		],
		messages: cancelAt(7),
	},
	// The child and the nested Subagent have both finished before the cancel.
	"nested-cancel-finished": {
		replies: [
			invoke("CHILD-TASK"),
			busy("Too late."),
			sendTo("NESTED-TASK", "PING-NESTED"),
			later({ text: "Done." }),
			...CHILD_STARTS_NESTED,
			...to("CHILD-TASK", ...texts("CHILD-1")),
			...to("NESTED-TASK", ...texts("NESTED-1", "NESTED-2")),
		],
		messages: cancelAt(6),
	},
};

export const SCENARIOS: Record<
	string,
	{ replies: ProbeReply[]; messages: ProbeMessage[] }
> = {
	tool: {
		replies: [
			runCommand({
				CommandLine: "echo probe-agy",
				WaitMsBeforeAsync: 5_000,
			}),
			{ text: "The command ran." },
		],
		messages: [{ method: "session/prompt", text: "Run `echo probe-agy`." }],
	},
	"wake-cancel": {
		replies: [
			...LAUNCH,
			runCommand({ CommandLine: "sleep 60", WaitMsBeforeAsync: 10_000 }),
		],
		messages: CANCEL_DURING_WAKE,
	},
	"wake-cancel-stream": {
		replies: [
			...LAUNCH,
			{ parts: [{ text: "Writing" }, { delayMs: 30_000 }, { text: " on" }] },
		],
		messages: CANCEL_DURING_WAKE,
	},
	...NESTED_SCENARIOS,
};

const USAGE = `Usage: bun scripts/probe-agy.ts [options] [-- <agy-acp-args...>]

Run a copy of agy without an account or key, in a throwaway HOME, against a
local fake Gemini server, and print the ACP messages in both directions.

  bun scripts/probe-agy.ts                          a prompt with a tool call
  bun scripts/probe-agy.ts --scenario wake-cancel   session/cancel in a promptless wake
  bun scripts/probe-agy.ts --scenario nested-cancel --out <dir>
                                                    a cancel with a nested Subagent

Scenarios: ${Object.keys(SCENARIOS).join(", ")}.
The nested ones are about a Subagent that another Subagent started.

Options:
  --scenario <name>  One of those listed above (default: tool)
  --replies <file>   Model replies, instead of the scenario's
  --messages <file>  ACP client messages, instead of the scenario's
  --prompt <text>    One session/prompt, instead of the scenario's messages
  --cwd <dir>        Working directory for agy (default: a temporary one)
  --agy-bin <path>   agy to copy (default: \`mise which agy\`, or agy on PATH)
  --timeout <ms>     Stop after this long (default: ${DEFAULT_TIMEOUT_MS})
  --idle <ms>        End once agy is quiet this long (default: ${DEFAULT_IDLE_MS})
  --out <dir>        Write wire.jsonl, requests.jsonl (with bodies), stderr.log
                     and each conversation's transcript under transcripts/
  --keep-home        Keep the temporary directory, without the copy of agy
  -h, --help         Show this help and exit

Both files are a JSON array or JSONL.

A reply answers one request that offers tools; a request without tools only asks
for a title and takes none. Once they run out, the answer is "done". A retried
request takes the next reply. "to" keeps a reply for the conversation whose first
message holds that text, such as a Subagent's prompt; the others share the
replies without it. "{{id:<text>}}" in a reply becomes the id of the conversation
whose first message holds <text>, once that one has asked the model. Each reply
has one of "text", "parts" or "error":

  {"text": "Done.", "delayMs": 500, "finishReason": "MAX_TOKENS"}
  {"to": "CHILD-TASK", "text": "Child done."}
  {"parts": [{"thought": "Hmm."},
             {"toolCall": {"name": "run_command",
               "args": {"CommandLine": "ls", "toolSummary": "List"}}},
             {"delayMs": 5000},
             {"usage": {"promptTokenCount": 10, "totalTokenCount": 10}},
             {"text": "Running."}]}
  {"error": {"code": 429, "message": "slow down", "status": "RESOURCE_EXHAUSTED"}}

A message is sent after those before it, once "on" holds and "delayMs" has
passed. "on" is "idle" (the default: every request sent has its response),
"sent" (at once), "wake" (agy asked the model with no prompt open) or
"request:<n>" (the model has had n requests with tools):

  {"method": "session/prompt", "text": "Go"}
  {"method": "session/cancel", "on": "wake", "delayMs": 2000}

The probe sends initialize and session/new itself and fills in sessionId. It
allows each permission request once and cancels each question.

Exits 0 once agy is quiet: every request has its response, no tool call is
running and nothing has happened for --idle. So a script that leaves a daemon
running ends at the timeout. Exits 124 on a timeout and 130 on Ctrl-C.
`;

function findAgy(): string {
	const mise = Bun.which("mise");
	if (mise) {
		const found = Bun.spawnSync([mise, "which", "agy"])
			.stdout.toString()
			.trim();
		if (found) return found;
	}
	const onPath = Bun.which("agy");
	if (onPath) return onPath;
	throw new Error("agy is not installed; pass --agy-bin");
}

type CliOptions = ProbeOptions & { outDir?: string };

function parseArgs(argv: string[]): CliOptions | "help" {
	const values: Record<string, string> = {};
	const valued = [
		"--scenario",
		"--replies",
		"--messages",
		"--prompt",
		"--cwd",
		"--agy-bin",
		"--timeout",
		"--idle",
		"--out",
	];
	let keepHome = false;
	let extraArgs: string[] = [];

	for (let i = 0; i < argv.length; i++) {
		const arg = argv[i] ?? "";
		if (arg === "--") {
			extraArgs = argv.slice(i + 1);
			break;
		}
		if (arg === "-h" || arg === "--help") return "help";
		if (arg === "--keep-home") {
			keepHome = true;
			continue;
		}
		if (!valued.includes(arg)) throw new Error(`Unknown option: ${arg}`);
		const value = argv[++i];
		if (value === undefined) throw new Error(`${arg} requires a value`);
		values[arg] = value;
	}

	const milliseconds = (flag: string): number | undefined => {
		const value = values[flag];
		if (value === undefined) return undefined;
		if (!/^\d+$/.test(value)) throw new Error(`${flag} takes milliseconds`);
		return Number(value);
	};

	const name = values["--scenario"] ?? "tool";
	const scenario = SCENARIOS[name];
	if (!scenario) throw new Error(`Unknown scenario: ${name}`);
	const {
		"--replies": replies,
		"--messages": messages,
		"--prompt": prompt,
	} = values;
	if (messages !== undefined && prompt !== undefined) {
		throw new Error("--messages and --prompt both say what to send");
	}

	return {
		agyBin: values["--agy-bin"] ?? findAgy(),
		replies: replies
			? parseReplies(readFileSync(replies, "utf8"))
			: scenario.replies,
		messages: messages
			? parseMessages(readFileSync(messages, "utf8"))
			: prompt !== undefined
				? [{ method: "session/prompt", text: prompt }]
				: scenario.messages,
		cwd: values["--cwd"],
		timeoutMs: milliseconds("--timeout"),
		idleMs: milliseconds("--idle"),
		outDir: values["--out"],
		keepHome,
		extraArgs,
	};
}

const jsonl = (values: unknown[]): string =>
	values.map((value) => `${JSON.stringify(value)}\n`).join("");

function report(result: ProbeResult, options: CliOptions): string {
	const { ended, exitCode, unsent } = result;
	const summary = JSON.stringify({
		ended,
		exitCode,
		unsent,
		...(options.keepHome && { keptDir: result.rootDir }),
	});
	if (options.outDir !== undefined) {
		const outDir = resolve(options.outDir);
		mkdirSync(outDir, { recursive: true });
		writeFileSync(join(outDir, "wire.jsonl"), jsonl(result.wire));
		writeFileSync(join(outDir, "requests.jsonl"), jsonl(result.requests));
		writeFileSync(join(outDir, "stderr.log"), result.stderr);
		const transcripts = join(outDir, "transcripts");
		rmSync(transcripts, { recursive: true, force: true });
		mkdirSync(transcripts);
		for (const [id, text] of Object.entries(result.transcripts)) {
			writeFileSync(join(transcripts, `${id}.jsonl`), text);
		}
		return `agy ${result.version}\n${outDir}\n${summary}\n`;
	}
	// The bodies hold agy's whole system prompt, so only --out writes them.
	const requests = result.requests.map(({ body: _, ...request }) => request);
	const stderr =
		result.stderr && `=== stderr ===\n${result.stderr.trimEnd()}\n`;
	return [
		`=== agy --version ===\n${result.version}\n`,
		`=== wire.jsonl ===\n${jsonl(result.wire)}`,
		`=== requests.jsonl ===\n${jsonl(requests)}`,
		...Object.entries(result.transcripts).map(
			([id, text]) => `=== transcript ${id} ===\n${text.trimEnd()}\n`,
		),
		stderr,
		`=== result ===\n${summary}\n`,
	].join("");
}

async function main(): Promise<void> {
	let options: CliOptions | "help";
	try {
		options = parseArgs(process.argv.slice(2));
	} catch (error) {
		const message = error instanceof Error ? error.message : String(error);
		console.error(`probe-agy: ${message}\n\n${USAGE}`);
		process.exitCode = 2;
		return;
	}
	if (options === "help") {
		process.stdout.write(USAGE);
		return;
	}

	const controller = new AbortController();
	// These stay installed, so a second Ctrl-C can't cut the cleanup short.
	for (const signal of ["SIGINT", "SIGTERM", "SIGHUP"] as const) {
		process.on(signal, () => controller.abort(signal));
	}
	const result = await runProbe({ ...options, signal: controller.signal });
	process.stdout.write(report(result, options));
	process.exitCode = result.exitCode;
}

if (import.meta.main) {
	await main();
}
