/**
 * The Stead pi extension. The pi adapter embeds this file, and Steady writes it to its state
 * directory and loads it into every pi it launches with `--extension`. It is never installed
 * into pi's own config.
 *
 * pi's RPC wire doesn't name its version or the entries it adds to a session, and has no way to
 * rewind. So in RPC mode this reports the first two and provides the third. In pi's own TUI,
 * during a Takeover, it tells Steady when the user moves to another session.
 *
 * `src/pi/wire.rs` reads what this writes in RPC mode, so change them together.
 */
import { spawn } from "node:child_process";
import {
	type ExtensionAPI,
	type ExtensionCommandContext,
	type ExtensionContext,
	type SessionEntry,
	type SessionManager,
	VERSION,
} from "@earendil-works/pi-coding-agent";

/** What one RPC status line says. */
type Report =
	| { type: "session"; id: string; version: string }
	| { type: "entry"; id: string; role: string; timestamp: number };

/** The status key and custom entry type that are Stead's. */
const KEY = "stead";
/** Set by the holder in everything it runs. */
const HOLDER_SOCKET = "STEAD_HOLDER_SOCKET";
/** Names the `steady` whose `hook` command reaches the holder. */
const STEADY = "STEAD_STEADY_BIN";
/** How long pi waits for `steady hook`, which only has to reach the holder. */
const HOOK_TIMEOUT_MS = 5_000;

/**
 * Where the process keeps the session it was in last. pi loads extensions anew for every
 * session, so nothing in this file would remember it.
 */
const LAST_SESSION = Symbol.for("stead.last-session");
const shared = globalThis as { [LAST_SESSION]?: string };

export default function stead(pi: ExtensionAPI): void {
	/** The entries that were reported or were there before. */
	const known = new Set<string>();

	pi.on("session_start", async (event, ctx) => {
		const id = ctx.sessionManager.getSessionId();
		const from = shared[LAST_SESSION];
		shared[LAST_SESSION] = id;
		for (const entry of ctx.sessionManager.getEntries()) {
			known.add(entry.id);
		}
		if (ctx.mode === "rpc") {
			report(ctx, { type: "session", id, version: VERSION });
		} else if (ctx.mode === "tui" && from !== undefined && from !== id) {
			await reportSwitch(ctx, { from, to: id, reason: event.reason });
		}
	});

	// pi tells extensions about a message before it adds the message to the session, so its entry
	// is there by the next of these. pi emits each of them on the wire only after this has run,
	// except `context`, which it doesn't emit at all.
	for (const event of [
		"message_start",
		"context",
		"tool_execution_start",
		"turn_end",
		"agent_end",
		"agent_settled",
	]) {
		pi.on(event, (_event, ctx) => {
			if (ctx.mode === "rpc") {
				reportEntries(ctx, known);
			}
		});
	}

	pi.registerCommand("stead-rewind", {
		description: "Rewind to an entry of this session (used by Stead)",
		handler: async (args, ctx) => {
			await ctx.waitForIdle();
			await rewind(ctx, args.trim());
		},
	});
}

function report(ctx: ExtensionContext, line: Report): void {
	ctx.ui.setStatus(KEY, JSON.stringify(line));
}

/** Reports the messages that were added to the current branch since the last time. */
function reportEntries(ctx: ExtensionContext, known: Set<string>): void {
	const added: SessionEntry[] = [];
	let id = ctx.sessionManager.getLeafId();
	while (id !== null && !known.has(id)) {
		known.add(id);
		const entry = ctx.sessionManager.getEntry(id);
		if (!entry) {
			break;
		}
		added.push(entry);
		id = entry.parentId;
	}
	for (const { id, message } of added.reverse()) {
		if (message) {
			const { role, timestamp } = message;
			report(ctx, { type: "entry", id, role, timestamp });
		}
	}
}

/**
 * Makes `target` the last entry of the conversation. What came after it stays in the session, on
 * a branch of its own.
 *
 * pi can navigate to an entry, but then goes to the one before if it is a user message, and
 * forgets where it was when the process ends. So this puts a marker after the target, which
 * pi resumes from, and navigates to that.
 */
async function rewind(
	ctx: ExtensionCommandContext,
	target: string,
): Promise<void> {
	// pi's types leave out the methods that change a session, but it is the same object.
	const session = ctx.sessionManager as SessionManager;
	const leaf = session.getLeafId();
	const last = lastToKeep(session, target);
	session.branch(last);
	const marker = session.appendCustomEntry(KEY, { rewoundTo: last });
	if (leaf === null) {
		session.resetLeaf();
	} else {
		session.branch(leaf);
	}
	try {
		const { cancelled } = await ctx.navigateTree(marker, { summarize: false });
		if (cancelled) {
			throw new Error("another extension cancelled it");
		}
	} catch (error) {
		// The marker is the last entry in the file, so pi would resume from it.
		session.appendCustomEntry(KEY, { rewindFailed: last });
		throw error;
	}
}

/**
 * The target, or the last of the tool results after it. A model refuses a conversation in which
 * a tool call has no result.
 */
function lastToKeep(session: SessionManager, target: string): string {
	if (!session.getEntry(target)) {
		throw new Error(`this session has no entry ${target}`);
	}
	let last = target;
	let at = target;
	for (const { id, parentId, message } of session.getEntries()) {
		if (parentId !== at) {
			continue;
		}
		if (message && message.role !== "toolResult") {
			break;
		}
		// An extension can add entries of its own between the results.
		at = id;
		if (message) {
			last = id;
		}
	}
	return last;
}

/** Hands a session switch to the holder, which queues it for Steady. */
async function reportSwitch(
	ctx: ExtensionContext,
	change: { from: string; to: string; reason?: string },
): Promise<void> {
	if (!process.env[HOLDER_SOCKET]) {
		return;
	}
	const frame = { harness: "pi", type: "session_switched", ...change };
	try {
		await hook(JSON.stringify(frame));
	} catch (error) {
		const reason = error instanceof Error ? error.message : String(error);
		ctx.ui.notify(
			`Stead can't follow this session switch: ${reason}`,
			"warning",
		);
	}
}

function hook(payload: string): Promise<void> {
	return new Promise((resolve, reject) => {
		const steady = process.env[STEADY] || "steady";
		const child = spawn(steady, ["hook"], {
			stdio: ["pipe", "ignore", "ignore"],
			timeout: HOOK_TIMEOUT_MS,
		});
		child.on("error", reject);
		child.on("close", (code, signal) => {
			if (code === 0) {
				resolve();
			} else {
				reject(new Error(`steady hook ended with ${signal ?? code}`));
			}
		});
		// It fails when the hook couldn't start or ended early, which the events above report.
		child.stdin.on("error", () => {});
		child.stdin.end(payload);
	});
}
