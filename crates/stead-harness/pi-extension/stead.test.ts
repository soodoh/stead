import { expect, mock, test } from "bun:test";
import type {
	ExtensionAPI,
	ExtensionCommandContext,
	ExtensionContext,
	SessionEntry,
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

type Handler = Parameters<ExtensionAPI["on"]>[1];

/** pi with only this extension, in a session. */
function start(session: Session, mode: ExtensionContext["mode"]) {
	const handlers = new Map<string, Handler>();
	let rewind: (args: string, ctx: ExtensionCommandContext) => Promise<void>;
	const reports: unknown[] = [];
	const ctx = {
		mode,
		sessionManager: session,
		ui: {
			setStatus(key: string, text: string | undefined) {
				expect(key).toBe("stead");
				reports.push(JSON.parse(text ?? ""));
			},
		},
		waitForIdle: async () => {},
		navigateTree: async (id: string): Promise<{ cancelled: boolean }> => {
			session.leaf = id;
			return { cancelled: false };
		},
	} satisfies ExtensionCommandContext;
	stead({
		on: (event, handler) => handlers.set(event, handler),
		registerCommand(name, command) {
			expect(name).toBe("stead-rewind");
			rewind = command.handler;
		},
	});
	const emit = async (event: string) => {
		await handlers.get(event)?.({}, ctx);
		return reports.splice(0);
	};
	return {
		ctx,
		emit,
		rewind: (args: string) => rewind(args, ctx),
	};
}

test("RPC mode reports the session and then each new entry once", async () => {
	const session = new Session("s1");
	session.add("user");
	const pi = start(session, "rpc");
	expect(await pi.emit("session_start")).toEqual([
		{ type: "session", id: "s1", version: "1.10.0" },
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
