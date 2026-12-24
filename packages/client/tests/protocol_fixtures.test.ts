import { describe, expect, test } from "bun:test";
import { readdirSync, readFileSync } from "node:fs";
import { join, relative, resolve } from "node:path";
import { parseScript, playScriptAgainstClient } from "./fixture-runner.ts";

const FIXTURES_DIR = resolve(import.meta.dir, "../../../fixtures/protocol");

const ENVIRONMENT_INDEX = "the Environment index stream is #337";

/**
 * Scripts that cover features built in later tickets, with the reason each is skipped.
 * Nothing here may be a server-only (`skip_client_run`) script or an M1 script,
 * and every entry must name an existing fixture file.
 */
const LATER_TICKET_SKIPS: Readonly<Record<string, string>> = {
	"backpressure/lagging_environment_index.jsonl": ENVIRONMENT_INDEX,
	"backpressure/lagging_past_pruned_changes.jsonl": ENVIRONMENT_INDEX,
	"backpressure/resync_in_place_of_an_attach_snapshot.jsonl":
		"Terminal streams are #338",
	"backpressure/terminal_resync.jsonl": "Terminal streams are #338",
	"environment_index/beside_a_thread_log.jsonl": ENVIRONMENT_INDEX,
	"environment_index/cursor_ahead.jsonl": ENVIRONMENT_INDEX,
	"environment_index/empty_index.jsonl": ENVIRONMENT_INDEX,
	"environment_index/epoch_mismatch.jsonl": ENVIRONMENT_INDEX,
	"environment_index/epoch_replaced_while_subscribed.jsonl": ENVIRONMENT_INDEX,
	"environment_index/idle_past_retention.jsonl": ENVIRONMENT_INDEX,
	"environment_index/no_duplicates.jsonl": ENVIRONMENT_INDEX,
	"environment_index/not_served.jsonl": ENVIRONMENT_INDEX,
	"environment_index/pruned_changes.jsonl": ENVIRONMENT_INDEX,
	"environment_index/reconnect_mid_snapshot.jsonl": ENVIRONMENT_INDEX,
	"environment_index/resume_after_reconnect.jsonl": ENVIRONMENT_INDEX,
	"environment_index/retention_expiry.jsonl": ENVIRONMENT_INDEX,
	"environment_index/snapshot_then_changes.jsonl": ENVIRONMENT_INDEX,
	"terminals/attach.jsonl": "Terminal streams are #338",
	"terminals/detach.jsonl": "Terminal streams are #338",
	"terminals/input.jsonl": "Terminal streams are #338",
	"terminals/latest_input_sets_the_size.jsonl": "Terminal streams are #338",
	"terminals/reconnect.jsonl": "Terminal streams are #338",
	"terminals/reconnect_mid_snapshot.jsonl": "Terminal streams are #338",
	"terminals/resize.jsonl": "Terminal streams are #338",
	"terminals/unknown_terminal.jsonl": "Terminal streams are #338",
};

function scriptsUnder(dir: string): string[] {
	const found: string[] = [];
	for (const entry of readdirSync(dir, { withFileTypes: true })) {
		const fullPath = join(dir, entry.name);
		if (entry.isDirectory()) {
			found.push(...scriptsUnder(fullPath));
		} else if (entry.name.endsWith(".jsonl")) {
			found.push(fullPath);
		}
	}
	found.sort();
	return found;
}

function toPosixRelative(path: string): string {
	return relative(FIXTURES_DIR, path).replaceAll("\\", "/");
}

describe("protocol fixtures (client mode)", () => {
	const scripts = scriptsUnder(FIXTURES_DIR);

	test("discovers scripts under fixtures/protocol and validates the skip list", () => {
		expect(scripts.length).toBeGreaterThan(0);

		const byRelPath = new Map(
			scripts.map((fullPath) => [
				toPosixRelative(fullPath),
				parseScript(readFileSync(fullPath, "utf8")),
			]),
		);

		for (const [name, reason] of Object.entries(LATER_TICKET_SKIPS)) {
			expect(reason.trim().length).toBeGreaterThan(0);
			const script = byRelPath.get(name);
			expect(script, `stale skip list entry: ${name}`).toBeDefined();
			expect(
				script?.setup.skip_client_run,
				`${name} already has skip_client_run and does not belong in LATER_TICKET_SKIPS`,
			).toBeUndefined();
		}
	});

	test("skips no required fixture", () => {
		const required = [
			"auth/local_auth_not_allowed.jsonl",
			"backpressure/lagging_thread_log.jsonl",
			"backpressure/page_while_lagging.jsonl",
			"dedupe/expires_after_24h.jsonl",
			"dedupe/resend_after_reconnect.jsonl",
			"fold/item_kinds.jsonl",
			"fold/patches.jsonl",
			"fold/rewind.jsonl",
			"requests/missing_client_request_id.jsonl",
			"requests/ping.jsonl",
			"resume/cursor_ahead.jsonl",
			"resume/epoch_mismatch.jsonl",
			"resume/epoch_replaced_while_subscribed.jsonl",
			"resume/no_cursor.jsonl",
			"resume/no_duplicates.jsonl",
			"resume/older_than_retention.jsonl",
			"resume/reconnect_mid_message.jsonl",
			"resume/snapshot_behind_head.jsonl",
			"resume/within_range.jsonl",
			"subscriptions/two_threads.jsonl",
			"subscriptions/unknown_thread.jsonl",
			"subscriptions/unsubscribe.jsonl",
			"tail/epoch_replaced_mid_page.jsonl",
			"tail/page.jsonl",
			"tail/page_refused.jsonl",
			"tail/page_within_budget.jsonl",
			"tail/patches_outside_the_window.jsonl",
			"tail/reconnect_mid_page.jsonl",
			"tail/snapshot.jsonl",
			"version/build_mismatch.jsonl",
			"version/build_mismatch_re_exec.jsonl",
			"version/build_mismatch_same_version.jsonl",
			"version/major_mismatch.jsonl",
			"version/match.jsonl",
		];
		for (const name of required) {
			expect(LATER_TICKET_SKIPS[name]).toBeUndefined();
			const script = parseScript(
				readFileSync(join(FIXTURES_DIR, name), "utf8"),
			);
			expect(script.setup.skip_client_run).toBeUndefined();
		}
	});

	for (const fullPath of scripts) {
		const name = toPosixRelative(fullPath);
		const text = readFileSync(fullPath, "utf8");
		const script = parseScript(text);

		if (script.setup.skip_client_run !== undefined) {
			test.skip(`${name} (fixture skip_client_run: ${script.setup.skip_client_run})`, () => {});
			continue;
		}
		const laterReason = LATER_TICKET_SKIPS[name];
		if (laterReason !== undefined) {
			test.skip(`${name} (${laterReason})`, () => {});
			continue;
		}

		test(name, () => {
			const result = playScriptAgainstClient(script);
			expect(result).toBeUndefined();
		});
	}
});

describe("fixture runner diagnostics", () => {
	const SETUP = [
		'{"step":"setup","about":"a ping","server":{"environment_id":"01ARZ3NDEKTSV4RRFFQ69G5FAV","build":{"version":"0.1.0","git_sha":"64e27120f2dfc4734c4b01a32f7f2ed8be3ed9be"},"capabilities":[],"nonce":"000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f","listener":"local"}}',
		'{"step":"server","frame":{"type":"server_hello","protocol_major":0,"build":{"version":"0.1.0","git_sha":"64e27120f2dfc4734c4b01a32f7f2ed8be3ed9be"},"environment_id":"01ARZ3NDEKTSV4RRFFQ69G5FAV","capabilities":[],"nonce":"000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f"}}',
		'{"step":"client","frame":{"type":"hello","protocol_major":0,"build":{"version":"0.1.0","git_sha":"64e27120f2dfc4734c4b01a32f7f2ed8be3ed9be"},"capabilities":[],"client_kind":"stead","auth":{"type":"local"}}}',
		'{"step":"server","frame":{"type":"welcome"}}',
		'{"step":"client_event","event":{"type":"connected","environment_id":"01ARZ3NDEKTSV4RRFFQ69G5FAV"}}',
	].join("\n");

	test("reports a frame the client did not send", () => {
		const text = [
			SETUP,
			'{"step":"action","action":{"type":"request","body":{"type":"ping"}}}',
			'{"step":"client","frame":{"type":"request","id":2,"body":{"type":"ping"}}}',
		].join("\n");
		const err = playScriptAgainstClient(parseScript(text));
		expect(err).toStartWith("line 7: expected the client to send");
	});

	test("reports an event the client did not emit", () => {
		const text = [
			SETUP,
			'{"step":"action","action":{"type":"request","body":{"type":"ping"}}}',
			'{"step":"client","frame":{"type":"request","id":1,"body":{"type":"ping"}}}',
			'{"step":"server","frame":{"type":"response","id":1,"result":{"type":"pong"}}}',
			'{"step":"client_event","event":{"type":"response","request_id":2,"result":{"type":"pong"}}}',
		].join("\n");
		const err = playScriptAgainstClient(parseScript(text));
		expect(err).toStartWith("line 9: expected the event");
	});

	test("reports items the client does not hold", () => {
		const text = [
			SETUP,
			'{"step":"action","action":{"type":"subscribe","thread_id":"t"}}',
			'{"step":"client","frame":{"type":"request","id":1,"body":{"type":"subscribe","subscription_id":1,"stream":{"type":"thread_log","thread_id":"t"}}}}',
			'{"step":"client_thread_log","subscription_id":1,"items":[{"id":"a"}]}',
		].join("\n");
		const err = playScriptAgainstClient(parseScript(text));
		expect(err).toStartWith("line 8: expected the client to hold");
	});

	test("reports a client frame the script does not expect", () => {
		const text = [
			SETUP,
			'{"step":"action","action":{"type":"request","body":{"type":"ping"}}}',
		].join("\n");
		const err = playScriptAgainstClient(parseScript(text));
		expect(err).toStartWith("after the last step, the client sent");
	});

	test("reports an event the script does not expect", () => {
		const withoutLastLine = SETUP.split("\n").slice(0, -1).join("\n");
		const err = playScriptAgainstClient(parseScript(withoutLastLine));
		expect(err).toStartWith("after the last step, the client emitted");
	});

	test("fails loudly when a script contains an unknown action", () => {
		const text = [
			SETUP,
			'{"step":"action","action":{"type":"future_action"}}',
		].join("\n");
		expect(() => parseScript(text)).toThrow(
			'line 6: unknown action "future_action"',
		);
	});
});
