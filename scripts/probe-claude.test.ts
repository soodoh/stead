import { describe, expect, test } from "bun:test";
import {
	chmodSync,
	existsSync,
	mkdtempSync,
	readFileSync,
	rmSync,
	writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import {
	classifyRequest,
	createProbeHome,
	formatSseResponse,
	parseReplies,
	runProbe,
} from "./probe-claude.ts";

function parseSse(raw: string): Array<{ event: string; data: unknown }> {
	return raw
		.split("\n\n")
		.filter((chunk) => chunk.trim() !== "")
		.map((chunk) => {
			let event = "";
			let data = "";
			for (const line of chunk.split("\n")) {
				if (line.startsWith("event: ")) event = line.slice("event: ".length);
				else if (line.startsWith("data: ")) data = line.slice("data: ".length);
			}
			return { event, data: JSON.parse(data) };
		});
}

describe("formatSseResponse", () => {
	test("serializes a text reply as Anthropic Messages SSE", () => {
		const raw = formatSseResponse(
			{ text: "hello world" },
			{ messageId: "msg_1", model: "claude-sonnet-4-6" },
		);
		const events = parseSse(raw);

		expect(events).toEqual([
			{
				event: "message_start",
				data: {
					type: "message_start",
					message: {
						id: "msg_1",
						type: "message",
						role: "assistant",
						content: [],
						model: "claude-sonnet-4-6",
						stop_reason: null,
						stop_sequence: null,
						usage: { input_tokens: 1, output_tokens: 0 },
					},
				},
			},
			{
				event: "content_block_start",
				data: {
					type: "content_block_start",
					index: 0,
					content_block: { type: "text", text: "" },
				},
			},
			{
				event: "content_block_delta",
				data: {
					type: "content_block_delta",
					index: 0,
					delta: { type: "text_delta", text: "hello world" },
				},
			},
			{
				event: "content_block_stop",
				data: { type: "content_block_stop", index: 0 },
			},
			{
				event: "message_delta",
				data: {
					type: "message_delta",
					delta: { stop_reason: "end_turn", stop_sequence: null },
					usage: { output_tokens: 1 },
				},
			},
			{
				event: "message_stop",
				data: { type: "message_stop" },
			},
		]);
	});

	test("serializes tool_use blocks and respects an explicit max_tokens stop_reason", () => {
		const raw = formatSseResponse(
			{
				content: [
					{ type: "text", text: "checking" },
					{
						type: "tool_use",
						id: "toolu_1",
						name: "Read",
						input: { file_path: "a.txt" },
					},
				],
				stop_reason: "max_tokens",
				usage: { input_tokens: 12, output_tokens: 34 },
			},
			{ messageId: "msg_2", model: "claude-sonnet-4-6" },
		);
		const events = parseSse(raw);

		expect(events).toEqual([
			{
				event: "message_start",
				data: {
					type: "message_start",
					message: {
						id: "msg_2",
						type: "message",
						role: "assistant",
						content: [],
						model: "claude-sonnet-4-6",
						stop_reason: null,
						stop_sequence: null,
						usage: { input_tokens: 12, output_tokens: 0 },
					},
				},
			},
			{
				event: "content_block_start",
				data: {
					type: "content_block_start",
					index: 0,
					content_block: { type: "text", text: "" },
				},
			},
			{
				event: "content_block_delta",
				data: {
					type: "content_block_delta",
					index: 0,
					delta: { type: "text_delta", text: "checking" },
				},
			},
			{
				event: "content_block_stop",
				data: { type: "content_block_stop", index: 0 },
			},
			{
				event: "content_block_start",
				data: {
					type: "content_block_start",
					index: 1,
					content_block: {
						type: "tool_use",
						id: "toolu_1",
						name: "Read",
						input: {},
					},
				},
			},
			{
				event: "content_block_delta",
				data: {
					type: "content_block_delta",
					index: 1,
					delta: {
						type: "input_json_delta",
						partial_json: '{"file_path":"a.txt"}',
					},
				},
			},
			{
				event: "content_block_stop",
				data: { type: "content_block_stop", index: 1 },
			},
			{
				event: "message_delta",
				data: {
					type: "message_delta",
					delta: { stop_reason: "max_tokens", stop_sequence: null },
					usage: { output_tokens: 34 },
				},
			},
			{
				event: "message_stop",
				data: { type: "message_stop" },
			},
		]);
	});

	test("defaults stop_reason to tool_use when a reply contains tool_use blocks", () => {
		const raw = formatSseResponse({
			content: [
				{
					type: "tool_use",
					id: "toolu_2",
					name: "Bash",
					input: { command: "pwd" },
				},
			],
		});
		const messageDelta = parseSse(raw).find((e) => e.event === "message_delta");

		expect(messageDelta?.data).toEqual({
			type: "message_delta",
			delta: { stop_reason: "tool_use", stop_sequence: null },
			usage: { output_tokens: 1 },
		});
	});

	test("serializes an SSE error event", () => {
		const raw = formatSseResponse({
			error: { type: "overloaded_error", message: "Overloaded" },
		});
		expect(parseSse(raw)).toEqual([
			{
				event: "error",
				data: {
					type: "error",
					error: { type: "overloaded_error", message: "Overloaded" },
				},
			},
		]);
	});
});

describe("classifyRequest", () => {
	test("classifies a no-tools title prompt as session-naming", () => {
		expect(
			classifyRequest({
				system: "Generate a concise title for the following conversation.",
				messages: [{ role: "user", content: "say hi" }],
			}),
		).toBe("session-naming");
	});

	test("classifies a request with only system messages as system-only", () => {
		expect(
			classifyRequest({
				tools: [{ name: "Bash" }],
				messages: [{ role: "system", content: "internal check" }],
			}),
		).toBe("system-only");
	});

	test("classifies a user turn with a trailing system message as main", () => {
		expect(
			classifyRequest({
				tools: [{ name: "Read" }],
				messages: [
					{ role: "user", content: "hi" },
					{ role: "system", content: "# Environment" },
				],
			}),
		).toBe("main");
	});

	test("classifies a normal user turn with tools as main even if the prompt mentions title", () => {
		expect(
			classifyRequest({
				tools: [{ name: "Read" }],
				messages: [{ role: "user", content: "suggest a title for this doc" }],
			}),
		).toBe("main");
	});

	test("classifies a no-tools user turn without naming cues as main", () => {
		expect(
			classifyRequest({
				tools: [],
				messages: [{ role: "user", content: "give this a title" }],
			}),
		).toBe("main");
	});
});

describe("parseReplies", () => {
	test("parses a JSON array of replies", () => {
		expect(
			parseReplies(
				JSON.stringify([
					{ text: "first" },
					{
						content: [
							{ type: "tool_use", name: "Read", input: { file_path: "x" } },
						],
						stop_reason: "tool_use",
					},
				]),
			),
		).toEqual([
			{ text: "first" },
			{
				content: [
					{ type: "tool_use", name: "Read", input: { file_path: "x" } },
				],
				stop_reason: "tool_use",
			},
		]);
	});

	test("parses JSONL replies ignoring blank lines", () => {
		expect(
			parseReplies(
				'\n{"text":"one"}\n\n{"error":{"type":"api_error","message":"boom"},"httpStatus":500}\n',
			),
		).toEqual([
			{ text: "one" },
			{ error: { type: "api_error", message: "boom" }, httpStatus: 500 },
		]);
	});

	test("rejects non-object replies", () => {
		expect(() => parseReplies('["not-an-object"]')).toThrow();
	});

	test("rejects httpStatus without error", () => {
		expect(() => parseReplies('[{"httpStatus":500}]')).toThrow();
	});
});

describe("createProbeHome", () => {
	test("creates isolated HOME and CLAUDE_CONFIG_DIR with onboarding config and cleans up", () => {
		const home = createProbeHome();
		const claudeJsonPath = join(home.homeDir, ".claude.json");
		const settingsJsonPath = join(home.configDir, "settings.json");

		try {
			expect(home.configDir).toBe(join(home.homeDir, ".claude"));
			expect(home.cwd).toBe(join(home.homeDir, "work"));
			expect(existsSync(home.cwd)).toBe(true);
			expect(JSON.parse(readFileSync(claudeJsonPath, "utf8"))).toEqual({
				hasCompletedOnboarding: true,
				hasSeenAutoDefaultNudge: true,
				projects: {
					[home.cwd]: { hasTrustDialogAccepted: true },
				},
			});
			expect(JSON.parse(readFileSync(settingsJsonPath, "utf8"))).toEqual({
				permissions: { allow: ["Agent"], defaultMode: "default" },
			});
		} finally {
			home.cleanup();
		}

		expect(existsSync(home.homeDir)).toBe(false);
	});

	test("trusts the resolved explicit cwd in .claude.json", () => {
		const customCwd = "./scripts";
		const home = createProbeHome({ cwd: customCwd });
		try {
			expect(home.cwd).toBe(resolve(customCwd));
			const claudeJson = JSON.parse(
				readFileSync(join(home.homeDir, ".claude.json"), "utf8"),
			);
			expect(claudeJson.projects).toEqual({
				[resolve(customCwd)]: { hasTrustDialogAccepted: true },
			});
		} finally {
			home.cleanup();
		}
	});
});

async function withTempDir<T>(
	prefix: string,
	fn: (dir: string) => Promise<T>,
): Promise<T> {
	const dir = mkdtempSync(join(tmpdir(), prefix));
	try {
		return await fn(dir);
	} finally {
		rmSync(dir, { recursive: true, force: true });
	}
}

function writeFakeClaude(dir: string, script: string): string {
	const binPath = join(dir, "fake-claude.ts");
	writeFileSync(binPath, `#!/usr/bin/env bun\n${script}`, "utf8");
	chmodSync(binPath, 0o755);
	return binPath;
}

describe("runProbe", () => {
	test("clears ambient env, answers background requests without consuming scripted replies, captures wire and transcripts, and cleans up", async () => {
		await withTempDir("probe-claude-test-", async (fixtureDir) => {
			const outDir = join(fixtureDir, "out");
			const previousApiKey = process.env.ANTHROPIC_API_KEY;
			const previousLeak = process.env.CLAUDE_CODE_EXTRA_LEAK;
			process.env.ANTHROPIC_API_KEY = "should-be-stripped";
			process.env.CLAUDE_CODE_EXTRA_LEAK = "should-be-stripped";

			try {
				const fakeBin = writeFakeClaude(
					fixtureDir,
					`
import { mkdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";

const base = process.env.ANTHROPIC_BASE_URL ?? "";
const configDir = process.env.CLAUDE_CONFIG_DIR ?? "";

const send = async (body: unknown) => {
	const res = await fetch(\`\${base}/v1/messages?beta=true\`, {
		method: "POST",
		headers: {
			"content-type": "application/json",
			authorization: \`Bearer \${process.env.ANTHROPIC_AUTH_TOKEN ?? ""}\`,
		},
		body: JSON.stringify(body),
	});
	return { status: res.status, text: await res.text() };
};

const naming = await send({
	system: "Generate a concise title for this session.",
	messages: [{ role: "user", content: "hi" }],
});
const systemOnly = await send({
	tools: [{ name: "Read" }],
	messages: [{ role: "system", content: "check" }],
});
const main1 = await send({
	tools: [{ name: "Read" }],
	messages: [{ role: "user", content: "first" }],
});
const main2 = await send({
	tools: [{ name: "Read" }],
	messages: [{ role: "user", content: "second" }],
});

const sessionDir = join(configDir, "projects", "test-proj");
const subagentDir = join(sessionDir, "sess-1", "subagents");
mkdirSync(subagentDir, { recursive: true });
writeFileSync(join(sessionDir, "sess-1.jsonl"), '{"type":"user","text":"first"}\\n');
writeFileSync(join(subagentDir, "agent-a.jsonl"), '{"type":"assistant","text":"sub"}\\n');

console.log(JSON.stringify({
	type: "probe_report",
	argv: process.argv.slice(2),
	home: process.env.HOME,
	configDir,
	hasApiKey: process.env.ANTHROPIC_API_KEY !== undefined,
	hasLeak: process.env.CLAUDE_CODE_EXTRA_LEAK !== undefined,
	authToken: process.env.ANTHROPIC_AUTH_TOKEN,
	naming,
	systemOnly,
	main1,
	main2,
}));
`,
				);

				const result = await runProbe({
					claudeBin: fakeBin,
					prompt: "first",
					outDir,
					replies: [
						{ text: "scripted-one" },
						{
							error: { type: "api_error", message: "boom" },
							httpStatus: 500,
						},
					],
				});

				expect(result.exitCode).toBe(0);
				expect(existsSync(result.homeDir)).toBe(false);

				const report = JSON.parse(result.wire.trim());
				expect(report.argv).toEqual(["-p", "first"]);
				expect(report.configDir).toBe(join(report.home, ".claude"));
				expect(report.hasApiKey).toBe(false);
				expect(report.hasLeak).toBe(false);
				expect(report.authToken).toBe("probe-dummy-token");
				expect(report.naming.status).toBe(200);
				expect(report.naming.text).toContain("Probe session");
				expect(report.systemOnly.status).toBe(200);
				expect(report.main1.status).toBe(200);
				expect(report.main1.text).toContain("scripted-one");
				expect(report.main2.status).toBe(500);
				expect(JSON.parse(report.main2.text)).toEqual({
					type: "error",
					error: { type: "api_error", message: "boom" },
				});

				expect(
					result.requests.map((r) => [r.kind, r.replyIndex, r.responseStatus]),
				).toEqual([
					["session-naming", null, 200],
					["system-only", null, 200],
					["main", 0, 200],
					["main", 1, 500],
				]);
				expect(result.transcripts).toEqual([
					{
						path: "projects/test-proj/sess-1.jsonl",
						content: '{"type":"user","text":"first"}\n',
					},
					{
						path: "projects/test-proj/sess-1/subagents/agent-a.jsonl",
						content: '{"type":"assistant","text":"sub"}\n',
					},
				]);

				expect(readFileSync(join(outDir, "wire.jsonl"), "utf8")).toBe(
					result.wire,
				);
				expect(
					readFileSync(join(outDir, "projects/test-proj/sess-1.jsonl"), "utf8"),
				).toBe('{"type":"user","text":"first"}\n');
				expect(
					readFileSync(
						join(outDir, "projects/test-proj/sess-1/subagents/agent-a.jsonl"),
						"utf8",
					),
				).toBe('{"type":"assistant","text":"sub"}\n');
			} finally {
				if (previousApiKey === undefined) {
					delete process.env.ANTHROPIC_API_KEY;
				} else {
					process.env.ANTHROPIC_API_KEY = previousApiKey;
				}
				if (previousLeak === undefined) {
					delete process.env.CLAUDE_CODE_EXTRA_LEAK;
				} else {
					process.env.CLAUDE_CODE_EXTRA_LEAK = previousLeak;
				}
			}
		});
	});

	test("does not duplicate -p when extraArgs already includes --print", async () => {
		await withTempDir("probe-claude-print-", async (fixtureDir) => {
			const fakeBin = writeFakeClaude(
				fixtureDir,
				`console.log(JSON.stringify(process.argv.slice(2)));`,
			);
			const result = await runProbe({
				claudeBin: fakeBin,
				prompt: "hi",
				extraArgs: ["--print", "--max-turns", "1"],
			});
			expect(result.exitCode).toBe(0);
			expect(JSON.parse(result.wire.trim())).toEqual([
				"--print",
				"--max-turns",
				"1",
				"hi",
			]);
		});
	});

	test("supports stream-json mode and preserves home when keepHome is true", async () => {
		await withTempDir("probe-claude-stream-", async (fixtureDir) => {
			let keptHomeDir: string | undefined;
			try {
				const fakeBin = writeFakeClaude(
					fixtureDir,
					`
const stdinText = await new Response(Bun.stdin.stream()).text();
console.log(JSON.stringify({ argv: process.argv.slice(2), stdinText }));
`,
				);

				const result = await runProbe({
					claudeBin: fakeBin,
					streamJson: true,
					prompt: "hello stream",
					keepHome: true,
				});
				keptHomeDir = result.homeDir;

				expect(result.exitCode).toBe(0);
				expect(existsSync(result.homeDir)).toBe(true);
				const output = JSON.parse(result.wire.trim());
				expect(output.argv).toEqual([
					"-p",
					"--input-format",
					"stream-json",
					"--output-format",
					"stream-json",
					"--verbose",
				]);
				expect(JSON.parse(output.stdinText.trim())).toEqual({
					type: "user",
					message: { role: "user", content: "hello stream" },
				});
			} finally {
				if (keptHomeDir) {
					rmSync(keptHomeDir, { recursive: true, force: true });
				}
			}
		});
	});
});

describe("CLI", () => {
	const scriptPath = join(import.meta.dir, "probe-claude.ts");

	test("--help prints usage and exits 0", async () => {
		const proc = Bun.spawn([process.execPath, scriptPath, "--help"], {
			stdout: "pipe",
			stderr: "pipe",
		});
		const [stdout, stderr, exitCode] = await Promise.all([
			new Response(proc.stdout).text(),
			new Response(proc.stderr).text(),
			proc.exited,
		]);
		expect(exitCode).toBe(0);
		expect(stderr).toBe("");
		expect(stdout).toContain("Usage:");
		expect(stdout).toContain("--replies");
		expect(stdout).toContain("--claude-bin");
		expect(stdout).toContain("--keep-home");
		expect(stdout).toContain("--stream-json");
	});

	test("runs end-to-end with --replies and --claude-bin and prints wire and transcripts", async () => {
		await withTempDir("probe-claude-cli-", async (fixtureDir) => {
			const repliesPath = join(fixtureDir, "replies.json");
			writeFileSync(repliesPath, JSON.stringify([{ text: "cli-reply" }]));
			const fakeBin = writeFakeClaude(
				fixtureDir,
				`
import { mkdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";

const res = await fetch(\`\${process.env.ANTHROPIC_BASE_URL}/v1/messages\`, {
	method: "POST",
	headers: { "content-type": "application/json" },
	body: JSON.stringify({
		tools: [{ name: "Read" }],
		messages: [{ role: "user", content: "hi" }],
	}),
});
const sse = await res.text();
const dir = join(process.env.CLAUDE_CONFIG_DIR ?? "", "projects", "p");
mkdirSync(dir, { recursive: true });
writeFileSync(join(dir, "s.jsonl"), '{"type":"result"}\\n');
console.log(JSON.stringify({ ok: sse.includes("cli-reply"), extra: process.argv.slice(2) }));
`,
			);

			const proc = Bun.spawn(
				[
					process.execPath,
					scriptPath,
					"--claude-bin",
					fakeBin,
					"--replies",
					repliesPath,
					"--prompt",
					"hi",
					"--",
					"--max-turns",
					"1",
				],
				{ stdout: "pipe", stderr: "pipe" },
			);
			const [stdout, exitCode] = await Promise.all([
				new Response(proc.stdout).text(),
				proc.exited,
			]);
			expect(exitCode).toBe(0);
			expect(stdout).toContain("=== wire.jsonl ===");
			expect(stdout).toContain('"ok":true');
			expect(stdout).toContain('"--max-turns","1"');
			expect(stdout).toContain("=== requests.jsonl ===");
			expect(stdout).toContain("=== transcript: projects/p/s.jsonl ===");
			expect(stdout).toContain('{"type":"result"}');
		});
	});

	test("cleans up temporary HOME on SIGTERM", async () => {
		await withTempDir("probe-claude-sigterm-", async (fixtureDir) => {
			const readyFile = join(fixtureDir, "home.txt");
			const fakeBin = writeFakeClaude(
				fixtureDir,
				`
import { writeFileSync } from "node:fs";
writeFileSync(${JSON.stringify(readyFile)}, process.env.HOME ?? "");
await new Promise((resolve) => setTimeout(resolve, 30_000));
`,
			);

			const proc = Bun.spawn(
				[process.execPath, scriptPath, "--claude-bin", fakeBin],
				{ stdout: "pipe", stderr: "pipe" },
			);
			const deadline = Date.now() + 5_000;
			while (!existsSync(readyFile) && Date.now() < deadline) {
				await Bun.sleep(10);
			}
			expect(existsSync(readyFile)).toBe(true);
			const probeHome = readFileSync(readyFile, "utf8");
			expect(existsSync(probeHome)).toBe(true);

			proc.kill("SIGTERM");
			const exitCode = await proc.exited;
			expect(exitCode).toBe(143);
			expect(existsSync(probeHome)).toBe(false);
		});
	});
});
