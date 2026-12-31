import {
	type Build,
	Client,
	type ClientAuth,
	type ClientConfig,
	type ClientEvent,
	type ClientKind,
	type Cursor,
	type DeviceSigner,
	decodeFrame,
	encodeFrame,
	PROTOCOL_MAJOR,
	type RequestBody,
	type SubscriptionId,
	type TerminalId,
	type TerminalSize,
	type ThreadId,
	type Ulid,
	type UuidV7,
	webCryptoSigner,
} from "../src/index.ts";
import { ManualClock } from "./manual-clock.ts";
import {
	createInMemoryTransport,
	type InMemorySteadyEnd,
	type InMemoryTransport,
} from "./memory-transport.ts";

/** How a script's client authenticates. A `private_key` is a raw Ed25519 seed in hex. */
type AuthSetup =
	| { type: "local" }
	| { type: "device"; device_id: Ulid; private_key: string }
	| { type: "pair"; code: string; device_name: string; private_key: string };

interface ClientSetup {
	protocol_major?: number;
	build?: Build;
	capabilities?: string[];
	client_kind?: ClientKind;
	auth?: AuthSetup;
	pinned_environment_id?: Ulid;
}

interface ServerSetup {
	build: Build;
}

export interface FixtureSetup {
	step: "setup";
	about: string;
	server: ServerSetup;
	client?: ClientSetup;
	skip_client_run?: string;
}

export type FixtureAction =
	| { type: "drop_transport" }
	| { type: "advance_clock"; millis: number }
	| {
			type: "request";
			body: unknown;
			client_request_id?: UuidV7;
	  }
	| {
			type: "subscribe";
			thread_id: ThreadId;
			cursor?: Cursor;
			tail?: number;
	  }
	| { type: "load_older"; subscription_id: SubscriptionId; limit: number }
	| { type: "subscribe_environment_index" }
	| { type: "unsubscribe"; subscription_id: SubscriptionId }
	| { type: "attach_terminal"; terminal_id: TerminalId; size: TerminalSize }
	| {
			type: "terminal_input";
			subscription_id: SubscriptionId;
			bytes: string;
	  }
	| {
			type: "resize_terminal";
			subscription_id: SubscriptionId;
			size: TerminalSize;
	  };

export type FixtureStep =
	| { step: "server"; frame: unknown }
	| { step: "client"; frame: unknown }
	| { step: "server_stream"; stream_id: number; bytes: string }
	| { step: "client_stream"; stream_id: number; bytes: string }
	| { step: "server_closes" }
	| { step: "client_stops_reading" }
	| { step: "append"; thread_id: string; entries: unknown[] }
	| {
			step: "replace_thread_log";
			thread_id: string;
			epoch: string;
			entries: unknown[];
	  }
	| { step: "change_environment_index"; changes: unknown[] }
	| { step: "prune_environment_index"; retained_from_seq: number }
	| { step: "replace_environment_index"; epoch: string; changes: unknown[] }
	| { step: "terminal_output"; terminal_id: TerminalId; bytes: string }
	| { step: "other_view_resizes"; terminal_id: TerminalId; size: TerminalSize }
	| { step: "notification_clicked"; click: unknown }
	| { step: "other_client_revokes_device"; device_id: string }
	| { step: "server_close_with_reason"; reason: string }
	| { step: "client_event"; event: unknown }
	| {
			step: "client_thread_log";
			subscription_id: SubscriptionId;
			items: unknown[];
	  }
	| { step: "action"; action: FixtureAction };

export interface FixtureScript {
	setup: FixtureSetup;
	steps: FixtureStep[];
}

const KNOWN_STEPS = new Set([
	"server",
	"client",
	"server_stream",
	"client_stream",
	"server_closes",
	"client_stops_reading",
	"append",
	"replace_thread_log",
	"change_environment_index",
	"prune_environment_index",
	"replace_environment_index",
	"terminal_output",
	"other_view_resizes",
	"notification_clicked",
	"other_client_revokes_device",
	"server_close_with_reason",
	"client_event",
	"client_thread_log",
	"action",
]);

const KNOWN_ACTIONS = new Set([
	"drop_transport",
	"advance_clock",
	"request",
	"subscribe",
	"subscribe_environment_index",
	"load_older",
	"unsubscribe",
	"attach_terminal",
	"terminal_input",
	"resize_terminal",
]);

export function parseScript(text: string): FixtureScript {
	const rawLines = text
		.split(/\r?\n/)
		.map((line, index) => ({ line: line.trim(), lineNumber: index + 1 }))
		.filter(({ line }) => line.length > 0);

	const first = rawLines[0];
	if (first === undefined) {
		throw new Error("the script is empty");
	}
	const setup = JSON.parse(first.line) as Partial<FixtureSetup>;
	if (setup.step !== "setup" || setup.server?.build === undefined) {
		throw new Error("line 1 must be the setup step");
	}

	const steps: FixtureStep[] = [];
	for (const { line, lineNumber } of rawLines.slice(1)) {
		const parsed = JSON.parse(line) as {
			step?: unknown;
			action?: { type?: unknown };
		};
		if (typeof parsed.step !== "string" || !KNOWN_STEPS.has(parsed.step)) {
			throw new Error(
				`line ${lineNumber}: unknown step ${JSON.stringify(parsed.step)}`,
			);
		}
		if (parsed.step === "action") {
			const actionType = parsed.action?.type;
			if (typeof actionType !== "string" || !KNOWN_ACTIONS.has(actionType)) {
				throw new Error(
					`line ${lineNumber}: unknown action ${JSON.stringify(actionType)}`,
				);
			}
		}
		steps.push(parsed as FixtureStep);
	}

	return { setup: setup as FixtureSetup, steps };
}

function getOrReconnect(
	current: InMemorySteadyEnd | null,
	transport: InMemoryTransport,
	clock: ManualClock,
	line: number,
): { steady: InMemorySteadyEnd } | { error: string } {
	if (current !== null) {
		return { steady: current };
	}
	let accepted = transport.accept();
	while (accepted === undefined && clock.fireNextTimer()) {
		accepted = transport.accept();
	}
	if (accepted === undefined) {
		return { error: `line ${line}: the client didn't connect` };
	}
	return { steady: accepted };
}

function decodeClientControlFrame(
	message: string | Uint8Array,
	line: number,
): { frame: unknown } | { error: string } {
	if (typeof message !== "string") {
		return {
			error: `line ${line}: the client sent a binary frame instead of a JSON control frame`,
		};
	}
	try {
		return { frame: JSON.parse(message) as unknown };
	} catch (error) {
		const detail = error instanceof Error ? error.message : String(error);
		return {
			error: `line ${line}: the client sent a frame that isn't JSON: ${detail}`,
		};
	}
}

/** The bytes a script spells as lowercase hex. */
function fromHex(hex: string): Uint8Array<ArrayBuffer> {
	return new Uint8Array(Buffer.from(hex, "hex"));
}

/** What comes before the 32 seed bytes in an Ed25519 private key's PKCS #8 form (RFC 8410). */
const PKCS8_ED25519_PREFIX = "302e020100300506032b657004220420";

/** The WebCrypto key pair of a script's fixed test key. */
export async function importTestKey(seedHex: string): Promise<CryptoKeyPair> {
	const pkcs8 = fromHex(PKCS8_ED25519_PREFIX + seedHex);
	const importPrivate = (extractable: boolean) =>
		crypto.subtle.importKey("pkcs8", pkcs8, "Ed25519", extractable, ["sign"]);
	// WebCrypto derives the public key only as a part of an exported private one.
	const { x } = await crypto.subtle.exportKey("jwk", await importPrivate(true));
	const publicKey = await crypto.subtle.importKey(
		"jwk",
		{ kty: "OKP", crv: "Ed25519", x },
		"Ed25519",
		true,
		["verify"],
	);
	return { privateKey: await importPrivate(false), publicKey };
}

/** A signer that lets the runner wait until the client has used every signature it asked for. */
class SettlingSigner implements DeviceSigner {
	private readonly signer: DeviceSigner;
	private pending: Promise<unknown> = Promise.resolve();

	constructor(signer: DeviceSigner) {
		this.signer = signer;
	}

	get publicKey() {
		return this.signer.publicKey;
	}

	sign(message: Uint8Array<ArrayBuffer>) {
		const signature = this.signer.sign(message);
		this.pending = signature;
		return signature;
	}

	async settled(): Promise<void> {
		await this.pending;
		// The client's own reactions to the signature all run before the next macrotask.
		await new Promise((resolve) => setImmediate(resolve));
	}
}

async function signerFor(
	auth: AuthSetup | undefined,
): Promise<SettlingSigner | undefined> {
	if (auth === undefined || auth.type === "local") {
		return undefined;
	}
	const keys = await importTestKey(auth.private_key);
	return new SettlingSigner(await webCryptoSigner(keys));
}

function clientAuth(
	auth: AuthSetup | undefined,
	signer: DeviceSigner | undefined,
): ClientAuth {
	if (auth === undefined || auth.type === "local" || signer === undefined) {
		return { type: "local" };
	}
	if (auth.type === "device") {
		return { type: "device", deviceId: auth.device_id, signer };
	}
	return {
		type: "pair",
		code: auth.code,
		deviceName: auth.device_name,
		signer,
	};
}

/** `event` as a script spells it, with its Terminal bytes in lowercase hex. */
function asScripted(event: ClientEvent): unknown {
	const hex = (bytes: Uint8Array) => Buffer.from(bytes).toString("hex");
	switch (event.type) {
		case "terminal_attached":
		case "terminal_resync":
			return { ...event, snapshot: hex(event.snapshot) };
		case "terminal_output":
			return { ...event, bytes: hex(event.bytes) };
		default:
			return event;
	}
}

/**
 * Plays `script` in client mode against `Client` over an in-memory transport.
 * Returns `undefined` on success, or an error string describing the first divergence.
 */
export async function playScriptAgainstClient(
	script: FixtureScript,
): Promise<string | undefined> {
	const clientSetup = script.setup.client;
	const signer = await signerFor(clientSetup?.auth);
	const config: ClientConfig = {
		protocolMajor: clientSetup?.protocol_major ?? PROTOCOL_MAJOR,
		build: clientSetup?.build ?? script.setup.server.build,
		capabilities: clientSetup?.capabilities ?? [],
		clientKind: clientSetup?.client_kind ?? "stead",
		auth: clientAuth(clientSetup?.auth, signer),
		pinnedEnvironmentId: clientSetup?.pinned_environment_id,
	};

	const clock = new ManualClock();
	const transport = createInMemoryTransport();
	const client = Client.connect({
		config,
		dial: transport.dial,
		clock,
		backoff: { initialMs: 1, maxMs: 1, jitter: 0 },
	});

	let current: InMemorySteadyEnd | null = null;
	const closeCurrent = (line: number): string | undefined => {
		if (current === null) {
			return `line ${line}: no connection is open to close`;
		}
		current.close();
		current = null;
		return undefined;
	};

	try {
		for (const [index, step] of script.steps.entries()) {
			// Line 1 is setup.
			const line = index + 2;

			switch (step.step) {
				case "server": {
					const conn = getOrReconnect(current, transport, clock, line);
					if ("error" in conn) {
						return conn.error;
					}
					current = conn.steady;
					current.sendJson(step.frame);
					await signer?.settled();
					break;
				}
				case "server_closes": {
					const err = closeCurrent(line);
					if (err !== undefined) {
						return err;
					}
					break;
				}
				case "client": {
					const conn = getOrReconnect(current, transport, clock, line);
					if ("error" in conn) {
						return conn.error;
					}
					current = conn.steady;
					const raw = current.receive();
					if (raw === undefined) {
						const suffix = current.isClosed()
							? "closed the connection"
							: "sent nothing";
						return `line ${line}: expected the client to send ${JSON.stringify(step.frame)}, but it ${suffix}`;
					}
					const decoded = decodeClientControlFrame(raw, line);
					if ("error" in decoded) {
						return decoded.error;
					}
					if (!Bun.deepEquals(decoded.frame, step.frame, true)) {
						return `line ${line}: expected the client to send ${JSON.stringify(step.frame)}, but it sent ${JSON.stringify(decoded.frame)}`;
					}
					break;
				}
				case "server_stream": {
					const conn = getOrReconnect(current, transport, clock, line);
					if ("error" in conn) {
						return conn.error;
					}
					current = conn.steady;
					current.send(
						encodeFrame({
							kind: "stream",
							streamId: step.stream_id,
							bytes: fromHex(step.bytes),
						}),
					);
					break;
				}
				case "client_stream": {
					const raw = current?.receive();
					if (raw === undefined || typeof raw === "string") {
						return `line ${line}: expected the client to send a binary frame, but it sent ${raw ?? "nothing"}`;
					}
					const frame = decodeFrame(raw);
					const sent =
						frame.kind === "stream"
							? {
									stream_id: frame.streamId,
									bytes: Buffer.from(frame.bytes).toString("hex"),
								}
							: frame;
					const expected = { stream_id: step.stream_id, bytes: step.bytes };
					if (!Bun.deepEquals(sent, expected, true)) {
						return `line ${line}: expected the client to send ${JSON.stringify(expected)}, but it sent ${JSON.stringify(sent)}`;
					}
					break;
				}
				case "client_event": {
					const emitted = client.events.tryNext();
					if (emitted === undefined) {
						return `line ${line}: expected the event ${JSON.stringify(step.event)}, but the client emitted nothing`;
					}
					if (!Bun.deepEquals(asScripted(emitted), step.event, true)) {
						return `line ${line}: expected the event ${JSON.stringify(step.event)}, but the client emitted ${JSON.stringify(asScripted(emitted))}`;
					}
					break;
				}
				case "client_thread_log": {
					const held = client.threadLog(step.subscription_id)?.items;
					if (!Bun.deepEquals(held, step.items, true)) {
						return `line ${line}: expected the client to hold ${JSON.stringify(step.items)}, but it holds ${JSON.stringify(held)}`;
					}
					break;
				}
				case "action": {
					switch (step.action.type) {
						case "drop_transport": {
							const err = closeCurrent(line);
							if (err !== undefined) {
								return err;
							}
							break;
						}
						case "request": {
							client.requestWithClientRequestId(
								step.action.body as RequestBody,
								step.action.client_request_id ?? null,
							);
							break;
						}
						case "advance_clock": {
							// The client's clock only paces reconnects; dedupe expiry is server-side.
							break;
						}
						case "subscribe": {
							const { thread_id, cursor, tail } = step.action;
							if (tail === undefined) {
								client.subscribeThreadLog(thread_id, cursor ?? null);
								break;
							}
							if (cursor !== undefined) {
								return `line ${line}: the client subscribes from a cursor or to a tail, not both`;
							}
							client.subscribeThreadLogTail(thread_id, tail);
							break;
						}
						case "subscribe_environment_index": {
							client.subscribeEnvironmentIndex();
							break;
						}
						case "unsubscribe": {
							client.unsubscribe(step.action.subscription_id);
							break;
						}
						case "load_older": {
							client.loadOlder(step.action.subscription_id, step.action.limit);
							break;
						}
						case "attach_terminal": {
							client.attachTerminal(step.action.terminal_id, step.action.size);
							break;
						}
						case "terminal_input": {
							client.terminalInput(
								step.action.subscription_id,
								fromHex(step.action.bytes),
							);
							break;
						}
						case "resize_terminal": {
							client.resizeTerminal(
								step.action.subscription_id,
								step.action.size,
							);
							break;
						}
					}
					break;
				}
				case "client_stops_reading":
				case "append":
				case "replace_thread_log":
				case "change_environment_index":
				case "prune_environment_index":
				case "replace_environment_index":
				case "terminal_output":
				case "other_view_resizes":
				case "notification_clicked":
				case "other_client_revokes_device":
				case "server_close_with_reason": {
					// Steps that only concern the server side are ignored in client mode.
					break;
				}
			}
		}

		if (current !== null) {
			const extra = current.receive();
			if (extra !== undefined) {
				const rendered =
					typeof extra === "string" ? extra : `<binary ${extra.byteLength}B>`;
				return `after the last step, the client sent ${rendered}`;
			}
		}
		const extraEvent = client.events.tryNext();
		if (extraEvent !== undefined) {
			return `after the last step, the client emitted ${JSON.stringify(asScripted(extraEvent))}`;
		}
		return undefined;
	} finally {
		client.close();
	}
}
