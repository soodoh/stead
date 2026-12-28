import { describe, expect, test } from "bun:test";
import {
	chmodSync,
	existsSync,
	mkdtempSync,
	readFileSync,
	realpathSync,
	rmSync,
	writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import {
	type FakeGeminiServer,
	parseMessages,
	parseReplies,
	runProbe,
	SCENARIOS,
	startFakeGeminiServer,
	type WireLine,
} from "./probe-agy.ts";

describe("parseReplies", () => {
	test("reads text, tool calls, delays and errors from a JSON array", () => {
		const replies = [
			{
				parts: [
					{ thought: "hmm" },
					{ toolCall: { name: "run_command", args: { CommandLine: "ls" } } },
					{ delayMs: 500 },
					{ text: "running" },
					{ usage: { promptTokenCount: 10, candidatesTokenCount: 2 } },
				],
			},
			{ delayMs: 100, text: "done", finishReason: "MAX_TOKENS" },
			{ error: { code: 429, message: "slow down" } },
		];
		expect(parseReplies(JSON.stringify(replies))).toEqual(replies);
	});

	test("reads JSONL, ignoring blank lines", () => {
		expect(parseReplies('\n{"text":"one"}\n\n{"text":"two"}\n')).toEqual([
			{ text: "one" },
			{ text: "two" },
		]);
	});

	test("rejects a reply that would not do what it says", () => {
		for (const raw of [
			'["text"]',
			"[{}]",
			'[{"txt":"typo"}]',
			'[{"text":"a","parts":[]}]',
			'[{"text":1}]',
			'[{"parts":[{"text":"a","delayMs":1}]}]',
			'[{"parts":[{"toolCall":{"args":{}}}]}]',
			'[{"delayMs":-1,"text":"a"}]',
			'[{"error":{"code":200,"message":"ok"}}]',
			'[{"error":{"code":500}}]',
			'[{"to":"","text":"a"}]',
			'[{"to":1,"text":"a"}]',
		]) {
			expect(() => parseReplies(raw), raw).toThrow();
		}
	});
});

describe("parseMessages", () => {
	test("reads ACP client messages with their triggers", () => {
		const messages = [
			{ method: "session/prompt", text: "Go" },
			{ method: "session/cancel", on: "wake", delayMs: 500 },
			{ method: "session/prompt", text: "Stop", on: "sent" },
			{ method: "session/set_mode", params: { modeId: "x" }, on: "request:3" },
		];
		expect(parseMessages(JSON.stringify(messages))).toEqual(messages);
	});

	test("rejects a message that could never be sent as written", () => {
		for (const raw of [
			'[{"text":"Go"}]',
			'[{"method":"session/cancel","on":"wakes"}]',
			'[{"method":"session/cancel","on":"request:0"}]',
			'[{"method":"session/cancel","delayMs":"1"}]',
			'[{"method":"session/cancel","delay":1}]',
			'[{"method":"session/cancel","text":"Go"}]',
			'[{"method":"session/prompt"}]',
		]) {
			expect(() => parseMessages(raw), raw).toThrow();
		}
	});
});

const TOOLS = [{ functionDeclarations: [{ name: "run_command" }] }];

function generate(
	server: FakeGeminiServer,
	body: unknown = { tools: TOOLS },
): Promise<Response> {
	return fetch(
		`${server.url}/v1beta/models/gemini:streamGenerateContent?alt=sse`,
		{ method: "POST", body: JSON.stringify(body) },
	);
}

async function chunks(response: Response): Promise<unknown[]> {
	return (await response.text())
		.split("\r\n\r\n")
		.filter((chunk) => chunk !== "")
		.map((chunk) => JSON.parse(chunk.replace(/^data: /, "")) as unknown);
}

const chunk = (
	parts: unknown[],
	extra: object = {},
	finishReason?: string,
) => ({
	candidates: [
		{
			content: { role: "model", parts },
			index: 0,
			...(finishReason && { finishReason }),
		},
	],
	modelVersion: "probe",
	responseId: expect.any(String),
	...extra,
});

describe("startFakeGeminiServer", () => {
	test("streams one chunk per part and reports usage with the last", async () => {
		const server = startFakeGeminiServer([
			{
				parts: [
					{ thought: "hmm" },
					{ toolCall: { name: "run_command", args: { CommandLine: "ls" } } },
					{ delayMs: 20 },
					{ usage: { promptTokenCount: 7 } },
					{ text: "ran" },
				],
			},
		]);
		try {
			expect(await chunks(await generate(server))).toEqual([
				chunk([{ text: "hmm", thought: true }]),
				chunk([
					{
						functionCall: {
							name: "run_command",
							args: { CommandLine: "ls" },
						},
					},
				]),
				chunk([], { usageMetadata: { promptTokenCount: 7 } }),
				chunk([{ text: "ran" }]),
				chunk(
					[],
					{
						usageMetadata: {
							promptTokenCount: 100,
							candidatesTokenCount: 5,
							totalTokenCount: 105,
						},
					},
					"STOP",
				),
			]);
		} finally {
			server.stop();
		}
	});

	test("answers a request without tools apart from the script", async () => {
		const server = startFakeGeminiServer([{ text: "scripted" }]);
		try {
			const title = await (await generate(server, {})).text();
			expect(title).toContain("Probe session");
			expect(await (await generate(server)).text()).toContain("scripted");
			expect(await (await generate(server)).text()).toContain('"done"');
			expect(server.requests.map((r) => [r.kind, r.reply])).toEqual([
				["title", null],
				["main", 0],
				["main", null],
			]);
		} finally {
			server.stop();
		}
	});

	// As agy sends it: the conversation's id in the system prompt, and its task
	// in its first message.
	const conversation = (id: string, task: string, ...later: string[]) => ({
		tools: TOOLS,
		systemInstruction: { parts: [{ text: `Conversation ID: ${id}\n` }] },
		contents: [task, ...later].map((text) => ({
			role: "user",
			parts: [{ text }],
		})),
	});

	test("keeps a script for each conversation that replies name", async () => {
		const server = startFakeGeminiServer([
			{ to: "CHILD", text: "child one" },
			{ text: "root one" },
			{ to: "NESTED", text: "nested one" },
			{ to: "CHILD", text: "child two" },
		]);
		const answer = async (body: unknown) =>
			(await (await generate(server, body)).text()).match(
				/"text":"([^"]*)"/,
			)?.[1];
		try {
			// The root's history quotes its child's task, which is not its own.
			expect(await answer(conversation("a", "ROOT", "Start CHILD"))).toBe(
				"root one",
			);
			expect(await answer(conversation("c", "NESTED"))).toBe("nested one");
			expect(await answer(conversation("b", "CHILD"))).toBe("child one");
			expect(await answer(conversation("b", "CHILD"))).toBe("child two");
			expect(await answer(conversation("b", "CHILD"))).toBe("done");
			expect(await answer(conversation("a", "ROOT"))).toBe("done");
			expect(server.requests.map((r) => [r.conversation, r.reply])).toEqual([
				["a", 1],
				["c", 2],
				["b", 0],
				["b", 3],
				["b", null],
				["a", null],
			]);
		} finally {
			server.stop();
		}
	});

	test("fills in the id of the conversation a placeholder names", async () => {
		const server = startFakeGeminiServer([
			{ to: "CHILD", text: "ready" },
			{
				parts: [
					{
						toolCall: {
							name: "manage_subagents",
							args: { Action: "kill", ConversationIds: ["{{id:CHILD}}"] },
						},
					},
					{ text: "Killed {{id:CHILD}}." },
				],
			},
			{ text: "{{id:NOBODY}}" },
		]);
		try {
			await (await generate(server, conversation("b-2", "CHILD"))).text();
			const killed = await generate(server, conversation("a-1", "ROOT"));
			const [call, text] = await chunks(killed);
			expect(call).toEqual(
				chunk([
					{
						functionCall: {
							name: "manage_subagents",
							args: { Action: "kill", ConversationIds: ["b-2"] },
						},
					},
				]),
			);
			expect(text).toEqual(chunk([{ text: "Killed b-2." }]));

			const unknown = await generate(server, conversation("a-1", "ROOT"));
			expect(unknown.status).toBe(400);
			expect(await unknown.text()).toContain("{{id:NOBODY}}");
		} finally {
			server.stop();
		}
	});

	test("answers a scripted error with its HTTP status", async () => {
		const server = startFakeGeminiServer([
			{ error: { code: 429, message: "slow down" } },
		]);
		try {
			const response = await generate(server);
			expect(response.status).toBe(429);
			expect(await response.json()).toEqual({
				error: { code: 429, message: "slow down", status: "UNKNOWN" },
			});
		} finally {
			server.stop();
		}
	});

	test("notes a request the client gave up on", async () => {
		const events: string[] = [];
		const server = startFakeGeminiServer(
			[{ parts: [{ text: "first" }, { delayMs: 60_000 }] }],
			(request, event) => events.push(`${request.seq} ${event}`),
		);
		try {
			const controller = new AbortController();
			const response = await fetch(
				`${server.url}/v1beta/models/gemini:streamGenerateContent?alt=sse`,
				{
					method: "POST",
					body: JSON.stringify({ tools: TOOLS }),
					signal: controller.signal,
				},
			);
			await response.body?.getReader().read();
			expect(server.inFlight()).toBe(1);
			controller.abort();
			while (server.inFlight() > 0) await Bun.sleep(5);
			expect(events).toEqual(["1 request", "1 aborted"]);
		} finally {
			server.stop();
		}
	});

	test("refuses a route agy is not expected to call", async () => {
		const server = startFakeGeminiServer([]);
		try {
			const response = await fetch(`${server.url}/v1beta/models`);
			expect(response.status).toBe(404);
			expect(server.requests[0]).toMatchObject({
				kind: "other",
				path: "/v1beta/models",
			});
		} finally {
			server.stop();
		}
	});
});

describe("SCENARIOS", () => {
	test("are scripts that --replies and --messages would accept", () => {
		expect(Object.keys(SCENARIOS)).toEqual([
			"tool",
			"wake-cancel",
			"wake-cancel-stream",
			"nested-message",
			"nested-kill",
			"nested-kill-all",
			"nested-kill-finished",
			"nested-cancel",
			"nested-cancel-finished",
		]);
		for (const { replies, messages } of Object.values(SCENARIOS)) {
			expect(parseReplies(JSON.stringify(replies))).toEqual(replies);
			expect(parseMessages(JSON.stringify(messages))).toEqual(messages);
		}
	});
});

/**
 * Stands in for `agy acp`. It leaves daemons behind in sessions of their own,
 * one of them orphaned, asks permission, asks the model, and wakes once.
 */
const FAKE_AGY = `#!/usr/bin/env bun
import { spawn } from "node:child_process";
import { mkdirSync, writeFileSync } from "node:fs";

if (process.argv.includes("--version")) {
	console.log("9.9.9");
	process.exit(0);
}

const idle = "setInterval(() => {}, 1000)";
const daemon = (command, args) => {
	const child = spawn(command, args, { detached: true, stdio: "ignore" });
	child.unref();
	return child.pid;
};
const pids = [process.pid, daemon(process.execPath, ["-e", idle]), daemon("sleep", ["300"])];
// A shell that starts a daemon and ends, a moment later.
const orphaner = spawn(process.execPath, ["-e", \`
	const child = require("node:child_process").spawn(process.execPath, ["-e", "\${idle}"], { detached: true, stdio: "ignore" });
	child.unref();
	console.log(child.pid);
	setTimeout(() => process.exit(0), 1500);
\`], { detached: true, stdio: ["ignore", "pipe", "ignore"] });
const orphan = await new Promise((resolve) => orphaner.stdout.once("data", resolve));
pids.push(Number(String(orphan)));
writeFileSync("state.json", JSON.stringify({ pids, env: process.env, args: process.argv.slice(2) }));
const logs = process.env.HOME + "/.gemini/antigravity-cli/brain/c1/.system_generated/logs";
mkdirSync(logs, { recursive: true });
writeFileSync(logs + "/transcript_full.jsonl", '{"step_index":0}\\n');

const send = (message) => process.stdout.write(JSON.stringify({ jsonrpc: "2.0", ...message }) + "\\n");
const askModel = async () => {
	const response = await fetch(process.env.GOOGLE_GEMINI_BASE_URL + "/v1beta/models/m:streamGenerateContent", {
		method: "POST",
		body: JSON.stringify({ tools: [{}] }),
	});
	return response.text();
};

let prompt;
for await (const line of console) {
	const message = JSON.parse(line);
	if (message.method === "initialize") send({ id: message.id, result: {} });
	else if (message.method === "session/new") send({ id: message.id, result: { sessionId: "s1" } });
	else if (message.method === "session/prompt") {
		prompt = message.id;
		send({ id: "ask", method: "session/request_permission", params: { options: [{ optionId: "no", kind: "reject_once" }, { optionId: "yes", kind: "allow_once" }] } });
	} else if (message.id === "ask") {
		await askModel();
		send({ id: prompt, result: { stopReason: "end_turn" } });
		setTimeout(askModel, 100);
	}
}
`;

interface FakeState {
	pids: number[];
	env: Record<string, string>;
	args: string[];
}

async function withFakeAgy<T>(
	fn: (agyBin: string, dir: string) => Promise<T>,
): Promise<T> {
	const dir = realpathSync(mkdtempSync(join(tmpdir(), "probe-agy-test-")));
	try {
		const agyBin = join(dir, "fake-agy");
		writeFileSync(agyBin, FAKE_AGY);
		chmodSync(agyBin, 0o755);
		return await fn(agyBin, dir);
	} finally {
		rmSync(dir, { recursive: true, force: true });
	}
}

const readState = (dir: string): FakeState =>
	JSON.parse(readFileSync(join(dir, "state.json"), "utf8")) as FakeState;

const isRunning = (pid: number): boolean => {
	const state = Bun.spawnSync(["ps", "-o", "state=", "-p", String(pid)])
		.stdout.toString()
		.trim();
	return state !== "" && !state.startsWith("Z");
};

/** The probe's temporary directory, which holds the fake's `HOME`. */
const probeRoot = (state: FakeState): string => dirname(state.env.HOME ?? "");

function expectNothingLeft(state: FakeState): void {
	expect(state.pids).toHaveLength(4);
	expect(state.pids.filter(isRunning)).toEqual([]);
	expect(probeRoot(state)).toContain("probe-agy-");
	expect(existsSync(probeRoot(state))).toBe(false);
}

const sent = (wire: WireLine[]): unknown[] =>
	wire.flatMap((line) => (line.stdin ? [line.stdin] : []));

describe("runProbe", () => {
	test("sends each message on its trigger to an isolated copy of agy", async () => {
		await withFakeAgy(async (agyBin, dir) => {
			process.env.PROBE_AGY_AMBIENT = "leaked";
			const result = await runProbe({
				agyBin,
				cwd: dir,
				replies: [{ text: "one" }, { text: "two" }],
				messages: [
					{ method: "session/prompt", text: "Go" },
					{ method: "session/cancel", on: "wake" },
				],
				idleMs: 500,
			}).finally(() => {
				delete process.env.PROBE_AGY_AMBIENT;
			});

			expect(result).toMatchObject({
				ended: "done",
				exitCode: 0,
				version: "9.9.9",
				unsent: [],
			});
			expect(sent(result.wire)).toMatchObject([
				{ id: 0, method: "initialize", params: { protocolVersion: 1 } },
				{ id: 1, method: "session/new", params: { cwd: dir } },
				{
					id: 2,
					method: "session/prompt",
					params: {
						sessionId: "s1",
						prompt: [{ type: "text", text: "Go" }],
					},
				},
				{ id: "ask", result: { outcome: { optionId: "yes" } } },
				{ method: "session/cancel", params: { sessionId: "s1" } },
			]);
			const order = result.wire.flatMap((line) => {
				if (line.model?.event === "request") return [`model ${line.model.seq}`];
				const message = line.stdin as { method?: string } | undefined;
				return message?.method === "session/cancel" ? ["cancel"] : [];
			});
			expect(order).toEqual(["model 1", "model 2", "cancel"]);

			const state = readState(dir);
			expect(state.args).toEqual(["acp", "--process-per-session"]);
			expect(state.env).toMatchObject({
				AGY_CLI_DISABLE_AUTO_UPDATE: "true",
				GEMINI_API_KEY: "dummy",
			});
			expect(state.env.PROBE_AGY_AMBIENT).toBeUndefined();
			expect(readFileSync(agyBin, "utf8")).toBe(FAKE_AGY);
			expect(result.transcripts).toEqual({ c1: '{"step_index":0}\n' });
			expectNothingLeft(state);
		});
	}, 30_000);

	test("leaves nothing behind when it times out", async () => {
		await withFakeAgy(async (agyBin, dir) => {
			const result = await runProbe({
				agyBin,
				cwd: dir,
				replies: [],
				messages: [{ method: "session/cancel", on: "request:99" }],
				// Room for a loaded machine to start the fake and its daemons.
				timeoutMs: 8_000,
			});

			expect(result).toMatchObject({
				ended: "timeout",
				exitCode: 124,
				unsent: [{ method: "session/cancel" }],
			});
			expectNothingLeft(readState(dir));
		});
	}, 30_000);
});

// Its command keeps stdout open after it is gone.
const DYING_AGY = `#!/usr/bin/env bun
import { spawn } from "node:child_process";
if (process.argv.includes("--version")) process.exit(0);
spawn("sleep", ["300"], { stdio: ["ignore", "inherit", "inherit"] }).unref();
setTimeout(() => process.exit(3), 100);
`;

describe("runProbe, when agy ends by itself", () => {
	test("reports its exit code, even while a command holds its output", async () => {
		await withFakeAgy(async (agyBin) => {
			writeFileSync(agyBin, DYING_AGY);
			const result = await runProbe({
				agyBin,
				replies: [],
				messages: [],
				timeoutMs: 10_000,
			});
			expect(result).toMatchObject({ ended: "agy-exited", exitCode: 3 });
			expect(existsSync(result.rootDir)).toBe(false);
		});
	}, 30_000);
});

describe("probe-agy.ts", () => {
	test("leaves nothing behind on Ctrl-C, and prints what it saw", async () => {
		await withFakeAgy(async (agyBin, dir) => {
			const replies = join(dir, "replies.json");
			writeFileSync(replies, '[{"delayMs":60000,"text":"late"}]');
			const probe = Bun.spawn(
				[
					process.execPath,
					join(import.meta.dir, "probe-agy.ts"),
					...["--agy-bin", agyBin, "--cwd", dir, "--replies", replies],
				],
				{ stdout: "pipe", stderr: "pipe" },
			);
			try {
				const state = join(dir, "state.json");
				while (!existsSync(state) && probe.exitCode === null) {
					await Bun.sleep(20);
				}
				probe.kill("SIGINT");
				expect(await probe.exited).toBe(130);
			} finally {
				// A no-op once it has exited, and it still cleans up if it hasn't.
				probe.kill("SIGTERM");
			}
			const output = await new Response(probe.stdout).text();
			expect(output).toContain("=== agy --version ===\n9.9.9\n");
			expect(output).toContain('"method":"session/prompt"');
			expectNothingLeft(readState(dir));
		});
	}, 30_000);
});
