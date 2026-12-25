#!/usr/bin/env bun
import {
	existsSync,
	mkdirSync,
	mkdtempSync,
	readdirSync,
	readFileSync,
	rmSync,
	writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, relative, resolve, sep } from "node:path";

export interface TextBlock {
	type: "text";
	text: string;
}

export interface ToolUseBlock {
	type: "tool_use";
	id?: string;
	name: string;
	input?: unknown;
}

export type ProbeContentBlock = TextBlock | ToolUseBlock;

export interface ProbeError {
	type: string;
	message: string;
}

export interface ProbeUsage {
	input_tokens?: number;
	output_tokens?: number;
}

export interface ProbeReply {
	text?: string;
	content?: ProbeContentBlock[];
	stop_reason?: string;
	model?: string;
	usage?: ProbeUsage;
	error?: ProbeError;
	httpStatus?: number;
}

export interface SseOptions {
	messageId?: string;
	model?: string;
}

export interface MessagesRequest {
	model?: string;
	system?: unknown;
	tools?: unknown[];
	messages?: Array<{ role?: string; content?: unknown }>;
	stream?: boolean;
}

export type RequestKind = "session-naming" | "system-only" | "main";

const DEFAULT_MODEL = "claude-sonnet-4-6";
const SESSION_NAMING_PATTERN =
	/\b(?:(?:concise|short|brief|\d+-\d+\s+word)\s+title|title for (?:this|the)(?: following)? (?:conversation|session|chat)|session (?:title|name)|name (?:this|the) (?:session|conversation|chat))\b/i;

const sseEvent = (event: string, data: unknown): string =>
	`event: ${event}\ndata: ${JSON.stringify(data)}\n\n`;

const sseBlock = (
	index: number,
	contentBlock: Record<string, unknown>,
	delta: Record<string, unknown>,
): string[] => [
	sseEvent("content_block_start", {
		type: "content_block_start",
		index,
		content_block: contentBlock,
	}),
	sseEvent("content_block_delta", {
		type: "content_block_delta",
		index,
		delta,
	}),
	sseEvent("content_block_stop", {
		type: "content_block_stop",
		index,
	}),
];

/** Serializes a scripted reply into Anthropic Messages API SSE frames. */
export function formatSseResponse(
	reply: ProbeReply,
	options: SseOptions = {},
): string {
	if (reply.error) {
		return sseEvent("error", {
			type: "error",
			error: reply.error,
		});
	}

	const id = options.messageId ?? "msg_probe_1";
	const model = reply.model ?? options.model ?? DEFAULT_MODEL;
	const blocks: ProbeContentBlock[] = reply.content ?? [
		{ type: "text", text: reply.text ?? "" },
	];
	const inputTokens = reply.usage?.input_tokens ?? 1;
	const outputTokens = reply.usage?.output_tokens ?? 1;
	const hasToolUse = blocks.some((block) => block.type === "tool_use");
	const stopReason =
		reply.stop_reason ?? (hasToolUse ? "tool_use" : "end_turn");

	const parts: string[] = [
		sseEvent("message_start", {
			type: "message_start",
			message: {
				id,
				type: "message",
				role: "assistant",
				content: [],
				model,
				stop_reason: null,
				stop_sequence: null,
				usage: { input_tokens: inputTokens, output_tokens: 0 },
			},
		}),
	];

	blocks.forEach((block, index) => {
		if (block.type === "text") {
			parts.push(
				...sseBlock(
					index,
					{ type: "text", text: "" },
					{ type: "text_delta", text: block.text },
				),
			);
			return;
		}
		const toolId = block.id ?? `toolu_probe_${index + 1}`;
		parts.push(
			...sseBlock(
				index,
				{
					type: "tool_use",
					id: toolId,
					name: block.name,
					input: {},
				},
				{
					type: "input_json_delta",
					partial_json: JSON.stringify(block.input ?? {}),
				},
			),
		);
	});

	parts.push(
		sseEvent("message_delta", {
			type: "message_delta",
			delta: { stop_reason: stopReason, stop_sequence: null },
			usage: { output_tokens: outputTokens },
		}),
		sseEvent("message_stop", { type: "message_stop" }),
	);
	return parts.join("");
}

function extractText(value: unknown): string {
	if (typeof value === "string") return value;
	if (!Array.isArray(value)) return "";
	return value
		.map((item) => {
			if (typeof item === "string") return item;
			if (
				item !== null &&
				typeof item === "object" &&
				"text" in item &&
				typeof item.text === "string"
			) {
				return item.text;
			}
			return "";
		})
		.join("\n");
}

/**
 * Classifies an Anthropic `/v1/messages` request so background calls
 * (session naming and `system`-only requests) can receive benign replies
 * without consuming scripted main-turn replies.
 */
export function classifyRequest(body: MessagesRequest): RequestKind {
	const messages = Array.isArray(body.messages) ? body.messages : [];
	if (
		messages.length === 0 ||
		messages.every((message) => message.role === "system")
	) {
		return "system-only";
	}
	const hasTools = Array.isArray(body.tools) && body.tools.length > 0;
	if (!hasTools) {
		const promptText = [
			extractText(body.system),
			...messages
				.filter((message) => message.role === "user")
				.map((message) => extractText(message.content)),
		].join("\n");
		if (SESSION_NAMING_PATTERN.test(promptText)) {
			return "session-naming";
		}
	}
	return "main";
}

const isPlainObject = (value: unknown): value is Record<string, unknown> =>
	value !== null && typeof value === "object" && !Array.isArray(value);

function validateReply(value: unknown, index: number): ProbeReply {
	if (!isPlainObject(value)) {
		throw new Error(`Reply #${index + 1} must be a JSON object`);
	}
	const record = value;
	if (record.text !== undefined && typeof record.text !== "string") {
		throw new Error(`Reply #${index + 1}: "text" must be a string`);
	}
	if (record.content !== undefined && !Array.isArray(record.content)) {
		throw new Error(`Reply #${index + 1}: "content" must be an array`);
	}
	if (record.httpStatus !== undefined) {
		if (typeof record.httpStatus !== "number") {
			throw new Error(`Reply #${index + 1}: "httpStatus" must be a number`);
		}
		if (record.error === undefined) {
			throw new Error(`Reply #${index + 1}: "httpStatus" requires "error"`);
		}
	}
	if (record.error !== undefined) {
		if (!isPlainObject(record.error)) {
			throw new Error(`Reply #${index + 1}: "error" must be an object`);
		}
		if (
			typeof record.error.type !== "string" ||
			typeof record.error.message !== "string"
		) {
			throw new Error(
				`Reply #${index + 1}: "error" must have string "type" and "message"`,
			);
		}
	}
	return record as ProbeReply;
}

/** Parses a JSON array or JSONL reply sequence into scripted replies. */
export function parseReplies(raw: string): ProbeReply[] {
	const trimmed = raw.trim();
	if (trimmed === "") return [];
	if (trimmed.startsWith("[")) {
		const parsed: unknown = JSON.parse(trimmed);
		if (!Array.isArray(parsed)) {
			throw new Error("Reply file must be a JSON array or JSONL");
		}
		return parsed.map(validateReply);
	}
	return trimmed
		.split(/\r?\n/)
		.map((line) => line.trim())
		.filter((line) => line !== "")
		.map((line, index) => validateReply(JSON.parse(line), index));
}

export interface ProbeHomeOptions {
	cwd?: string;
}

export interface ProbeHome {
	homeDir: string;
	configDir: string;
	cwd: string;
	cleanup: () => void;
}

/**
 * Creates a throwaway `HOME` and `CLAUDE_CONFIG_DIR` pre-populated with the
 * onboarding config documented in `docs/agents/harness-sources.md`.
 */
export function createProbeHome(options: ProbeHomeOptions = {}): ProbeHome {
	const homeDir = mkdtempSync(join(tmpdir(), "probe-claude-"));
	const configDir = join(homeDir, ".claude");
	mkdirSync(configDir, { recursive: true });

	const cwd =
		options.cwd !== undefined ? resolve(options.cwd) : join(homeDir, "work");
	if (options.cwd === undefined) {
		mkdirSync(cwd, { recursive: true });
	}

	writeFileSync(
		join(homeDir, ".claude.json"),
		JSON.stringify({
			hasCompletedOnboarding: true,
			hasSeenAutoDefaultNudge: true,
			projects: {
				[cwd]: { hasTrustDialogAccepted: true },
			},
		}),
	);
	writeFileSync(
		join(configDir, "settings.json"),
		JSON.stringify({
			permissions: { allow: ["Agent"], defaultMode: "default" },
		}),
	);

	return {
		homeDir,
		configDir,
		cwd,
		cleanup: () => rmSync(homeDir, { recursive: true, force: true }),
	};
}

export interface RecordedRequest {
	seq: number;
	kind: RequestKind;
	method: string;
	path: string;
	replyIndex: number | null;
	exhausted: boolean;
	responseStatus: number;
	body: MessagesRequest;
}

export interface FakeAnthropicServer {
	url: string;
	requests: RecordedRequest[];
	stop: () => void;
}

/**
 * Starts a localhost HTTP server answering `POST /v1/messages` with Anthropic
 * Messages SSE frames from `replies`. Background session-naming and
 * `system`-only requests get benign replies without advancing the cursor.
 */
export function startFakeAnthropicServer(
	replies: ProbeReply[],
): FakeAnthropicServer {
	const requests: RecordedRequest[] = [];
	let cursor = 0;

	const server = Bun.serve({
		hostname: "127.0.0.1",
		port: 0,
		async fetch(req) {
			const url = new URL(req.url);
			if (req.method !== "POST" || url.pathname !== "/v1/messages") {
				return Response.json(
					{
						type: "error",
						error: {
							type: "not_found_error",
							message: `Unsupported route: ${req.method} ${url.pathname}`,
						},
					},
					{ status: 404 },
				);
			}

			let body: MessagesRequest;
			try {
				body = (await req.json()) as MessagesRequest;
			} catch {
				return Response.json(
					{
						type: "error",
						error: {
							type: "invalid_request_error",
							message: "Request body must be valid JSON",
						},
					},
					{ status: 400 },
				);
			}

			const seq = requests.length + 1;
			const kind = classifyRequest(body);
			let replyIndex: number | null = null;
			let exhausted = false;
			let reply: ProbeReply;

			if (kind === "session-naming") {
				reply = { text: "Probe session" };
			} else if (kind === "system-only") {
				reply = { text: "ok" };
			} else if (cursor < replies.length) {
				replyIndex = cursor;
				reply = replies[cursor] ?? { text: "done" };
				cursor += 1;
			} else {
				exhausted = true;
				reply = { text: "done" };
			}

			const isHttpError =
				reply.error !== undefined && reply.httpStatus !== undefined;
			const responseStatus = isHttpError ? (reply.httpStatus ?? 500) : 200;

			requests.push({
				seq,
				kind,
				method: req.method,
				path: `${url.pathname}${url.search}`,
				replyIndex,
				exhausted,
				responseStatus,
				body,
			});

			if (isHttpError) {
				return Response.json(
					{ type: "error", error: reply.error },
					{ status: responseStatus },
				);
			}

			const sse = formatSseResponse(reply, {
				messageId: `msg_probe_${seq}`,
				model: typeof body.model === "string" ? body.model : undefined,
			});
			return new Response(sse, {
				status: 200,
				headers: {
					"content-type": "text/event-stream; charset=utf-8",
					"cache-control": "no-cache",
				},
			});
		},
	});

	return {
		url: `http://127.0.0.1:${server.port}`,
		requests,
		stop: () => server.stop(true),
	};
}

export interface TranscriptFile {
	path: string;
	content: string;
}

function collectTranscripts(configDir: string): TranscriptFile[] {
	const projectsDir = join(configDir, "projects");
	if (!existsSync(projectsDir)) return [];

	const files: TranscriptFile[] = [];
	const walk = (dir: string): void => {
		for (const entry of readdirSync(dir, { withFileTypes: true })) {
			const fullPath = join(dir, entry.name);
			if (entry.isDirectory()) {
				walk(fullPath);
			} else if (entry.isFile() && entry.name.endsWith(".jsonl")) {
				files.push({
					path: relative(configDir, fullPath).split(sep).join("/"),
					content: readFileSync(fullPath, "utf8"),
				});
			}
		}
	};
	walk(projectsDir);
	files.sort((a, b) => a.path.localeCompare(b.path));
	return files;
}

const DEFAULT_AUTH_TOKEN = "probe-dummy-token";
const PASSTHROUGH_ENV_KEYS = ["PATH", "TMPDIR", "LANG", "LC_ALL", "LC_CTYPE"];

const formatRequestsJsonl = (requests: RecordedRequest[]): string =>
	requests.map((r) => `${JSON.stringify(r)}\n`).join("");

function buildIsolatedEnv(
	home: ProbeHome,
	baseUrl: string,
): Record<string, string> {
	const env: Record<string, string> = {};
	for (const key of PASSTHROUGH_ENV_KEYS) {
		const value = process.env[key];
		if (value !== undefined) env[key] = value;
	}
	env.HOME = home.homeDir;
	env.CLAUDE_CONFIG_DIR = home.configDir;
	env.ANTHROPIC_BASE_URL = baseUrl;
	env.ANTHROPIC_AUTH_TOKEN = DEFAULT_AUTH_TOKEN;
	return env;
}

export interface ProbeOptions {
	claudeBin?: string;
	cwd?: string;
	prompt?: string;
	streamJson?: boolean;
	replies?: ProbeReply[];
	extraArgs?: string[];
	keepHome?: boolean;
	outDir?: string;
	forwardStdin?: boolean;
}

export interface ProbeResult {
	exitCode: number;
	homeDir: string;
	cwd: string;
	wire: string;
	stderr: string;
	requests: RecordedRequest[];
	transcripts: TranscriptFile[];
}

function hasFlag(args: string[], ...flags: string[]): boolean {
	return args.some((arg) =>
		flags.some((flag) => arg === flag || arg.startsWith(`${flag}=`)),
	);
}

function buildClaudeArgs(options: ProbeOptions): string[] {
	const extraArgs = options.extraArgs ?? [];
	if (options.streamJson) {
		const defaults: string[] = [];
		if (!hasFlag(extraArgs, "-p", "--print")) defaults.push("-p");
		if (!hasFlag(extraArgs, "--input-format")) {
			defaults.push("--input-format", "stream-json");
		}
		if (!hasFlag(extraArgs, "--output-format")) {
			defaults.push("--output-format", "stream-json");
		}
		if (!hasFlag(extraArgs, "--verbose")) defaults.push("--verbose");
		return [...defaults, ...extraArgs];
	}
	if (options.prompt !== undefined) {
		if (hasFlag(extraArgs, "-p", "--print")) {
			return [...extraArgs, options.prompt];
		}
		return ["-p", options.prompt, ...extraArgs];
	}
	return [...extraArgs];
}

/**
 * Runs `claude` (or `--claude-bin`) against a local fake Anthropic SSE server
 * inside a throwaway `HOME`/`CLAUDE_CONFIG_DIR` with a cleared environment,
 * returning wire output, captured HTTP requests, and discovered session and
 * subagent JSONL files.
 */
export async function runProbe(options: ProbeOptions): Promise<ProbeResult> {
	const home = createProbeHome({ cwd: options.cwd });
	const server = startFakeAnthropicServer(options.replies ?? [{ text: "ok" }]);
	let child: ReturnType<typeof Bun.spawn> | undefined;
	let cleanedUp = false;

	const cleanup = (): void => {
		if (cleanedUp) return;
		cleanedUp = true;
		server.stop();
		if (!options.keepHome) {
			home.cleanup();
		}
	};

	const onSignal = (signal: NodeJS.Signals): void => {
		child?.kill(signal);
		cleanup();
		process.exit(signal === "SIGINT" ? 130 : 143);
	};

	process.once("SIGINT", onSignal);
	process.once("SIGTERM", onSignal);

	try {
		const env = buildIsolatedEnv(home, server.url);
		const args = buildClaudeArgs(options);
		const stdin =
			options.streamJson && options.prompt !== undefined
				? new Response(
						`${JSON.stringify({
							type: "user",
							message: { role: "user", content: options.prompt },
						})}\n`,
					)
				: options.streamJson && options.forwardStdin
					? Bun.stdin.stream()
					: "ignore";

		const proc = Bun.spawn([options.claudeBin ?? "claude", ...args], {
			cwd: home.cwd,
			env,
			stdin,
			stdout: "pipe",
			stderr: "pipe",
		});
		child = proc;

		const [wire, stderr, exitCode] = await Promise.all([
			new Response(proc.stdout).text(),
			new Response(proc.stderr).text(),
			proc.exited,
		]);

		const transcripts = collectTranscripts(home.configDir);

		if (options.outDir !== undefined) {
			const outDir = resolve(options.outDir);
			mkdirSync(outDir, { recursive: true });
			writeFileSync(join(outDir, "wire.jsonl"), wire, "utf8");
			writeFileSync(
				join(outDir, "requests.jsonl"),
				formatRequestsJsonl(server.requests),
				"utf8",
			);
			if (stderr !== "") {
				writeFileSync(join(outDir, "stderr.log"), stderr, "utf8");
			}
			for (const transcript of transcripts) {
				const dest = join(outDir, transcript.path);
				mkdirSync(dirname(dest), { recursive: true });
				writeFileSync(dest, transcript.content, "utf8");
			}
		}

		return {
			exitCode,
			homeDir: home.homeDir,
			cwd: home.cwd,
			wire,
			stderr,
			requests: server.requests,
			transcripts,
		};
	} finally {
		process.off("SIGINT", onSignal);
		process.off("SIGTERM", onSignal);
		cleanup();
	}
}

const USAGE = `Usage: bun scripts/probe-claude.ts [options] [-- <claude-args...>]

Run Claude Code without login against a local fake Anthropic Messages SSE server
inside a throwaway HOME and CLAUDE_CONFIG_DIR.

Options:
  --replies <file>     JSON array or JSONL file of scripted replies
  --prompt <text>      Prompt text (-p arg, or stream-json user message)
  --stream-json        Run with -p --input-format stream-json --output-format stream-json --verbose
  --cwd <dir>          Working directory for Claude (default: <home>/work)
  --claude-bin <path>  Claude binary to run (default: claude)
  --out <dir>          Write wire.jsonl, requests.jsonl, stderr.log and transcripts to <dir>
  --keep-home          Do not remove the temporary HOME directory on exit
  -h, --help           Show this help and exit
`;

function parseArgs(argv: string[]): ProbeOptions | "help" {
	const options: ProbeOptions = { forwardStdin: true };
	const extraArgs: string[] = [];

	const takeValue = (flag: string, index: number): string => {
		const value = argv[index + 1];
		if (value === undefined) {
			throw new Error(`${flag} requires a value`);
		}
		return value;
	};

	for (let i = 0; i < argv.length; i++) {
		const arg = argv[i] ?? "";
		if (arg === "--") {
			extraArgs.push(...argv.slice(i + 1));
			break;
		}
		switch (arg) {
			case "-h":
			case "--help":
				return "help";
			case "--stream-json":
				options.streamJson = true;
				break;
			case "--keep-home":
				options.keepHome = true;
				break;
			case "--replies": {
				const file = takeValue(arg, i);
				i += 1;
				options.replies = parseReplies(readFileSync(file, "utf8"));
				break;
			}
			case "--prompt":
				options.prompt = takeValue(arg, i);
				i += 1;
				break;
			case "--cwd":
				options.cwd = takeValue(arg, i);
				i += 1;
				break;
			case "--claude-bin":
				options.claudeBin = takeValue(arg, i);
				i += 1;
				break;
			case "--out":
				options.outDir = takeValue(arg, i);
				i += 1;
				break;
			default:
				throw new Error(`Unknown option: ${arg}`);
		}
	}

	if (extraArgs.length > 0) {
		options.extraArgs = extraArgs;
	}
	return options;
}

const ensureTrailingNewline = (text: string): string =>
	text === "" || text.endsWith("\n") ? text : `${text}\n`;

async function main(): Promise<void> {
	let parsed: ProbeOptions | "help";
	try {
		parsed = parseArgs(process.argv.slice(2));
	} catch (error) {
		const message = error instanceof Error ? error.message : String(error);
		console.error(`probe-claude: ${message}\n\n${USAGE}`);
		process.exit(2);
	}
	if (parsed === "help") {
		process.stdout.write(USAGE);
		return;
	}

	const result = await runProbe(parsed);
	if (parsed.outDir !== undefined) {
		console.log(
			JSON.stringify(
				{
					exitCode: result.exitCode,
					outDir: resolve(parsed.outDir),
					...(parsed.keepHome ? { homeDir: result.homeDir } : {}),
					requests: result.requests.length,
					transcripts: result.transcripts.map((t) => t.path),
				},
				null,
				2,
			),
		);
	} else {
		const sections: string[] = [];
		if (parsed.keepHome) {
			sections.push(`=== home ===\n${result.homeDir}\n`);
		}
		sections.push(`=== wire.jsonl ===\n${ensureTrailingNewline(result.wire)}`);
		sections.push(
			`=== requests.jsonl ===\n${formatRequestsJsonl(result.requests)}`,
		);
		for (const transcript of result.transcripts) {
			sections.push(
				`=== transcript: ${transcript.path} ===\n${ensureTrailingNewline(transcript.content)}`,
			);
		}
		if (result.stderr !== "") {
			sections.push(`=== stderr ===\n${ensureTrailingNewline(result.stderr)}`);
		}
		process.stdout.write(sections.join(""));
	}
	process.exit(result.exitCode);
}

if (import.meta.main) {
	await main();
}
