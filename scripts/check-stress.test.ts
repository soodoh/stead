import { expect, test } from "bun:test";
import {
	selectTestBinaries,
	stressFilterset,
	type TestBinary,
} from "./check-stress.ts";

const binary = (crate: string, name: string, root = `${name}.rs`) => ({
	package: crate,
	name,
	root: `crates/${crate}/tests/${root}`,
});

const hold = binary("daemon", "hold");
const serve = binary("daemon", "serve");
const serverFixtures = binary(
	"protocol",
	"protocol_fixtures",
	"protocol_fixtures/main.rs",
);
const codec = binary("protocol", "codec");
const clientFixtures = binary(
	"client",
	"protocol_fixtures",
	"protocol_fixtures/main.rs",
);
const socket = binary("client", "unix_socket");
const binaries: TestBinary[] = [
	hold,
	serve,
	serverFixtures,
	codec,
	clientFixtures,
	socket,
];

const select = (changed: string[], sources: Record<string, string> = {}) =>
	selectTestBinaries(binaries, new Map(Object.entries(sources)), changed);

test("a changed test file selects its binary", () => {
	expect(select(["crates/daemon/tests/hold.rs"])).toEqual([hold]);
});

test("changes outside integration test sources select nothing", () => {
	expect(
		select([
			"Cargo.lock",
			"crates/daemon/src/lib.rs",
			"crates/protocol/tests/golden/thread_log/unknown_patch.json",
		]),
	).toEqual([]);
});

test("a deleted test file selects nothing", () => {
	expect(select(["crates/daemon/tests/removed.rs"])).toEqual([]);
});

test("a shared module selects all of its crate's binaries", () => {
	expect(select(["crates/daemon/tests/common/mod.rs"])).toEqual([hold, serve]);
	expect(select(["crates/daemon/tests/support/wire.rs"])).toEqual([
		hold,
		serve,
	]);
});

test("a module of a directory binary selects only that binary", () => {
	expect(select(["crates/protocol/tests/protocol_fixtures/server.rs"])).toEqual(
		[serverFixtures],
	);
});

test("a file included by #[path] also selects the binaries including it", () => {
	const sources = {
		"crates/client/tests/protocol_fixtures/main.rs":
			'#[path = "../../../protocol/tests/protocol_fixtures/script.rs"]\nmod script;\n',
	};
	expect(
		select(["crates/protocol/tests/protocol_fixtures/script.rs"], sources),
	).toEqual([serverFixtures, clientFixtures]);
});

test("the filterset names each binary with its crate", () => {
	expect(stressFilterset([serverFixtures, clientFixtures, hold])).toBe(
		"(binary_id(protocol::protocol_fixtures) + binary_id(client::protocol_fixtures) + binary_id(daemon::hold))",
	);
});

test("the filterset leaves a pure test out of the binary listed for it", () => {
	const replay = binary("harness", "replay");
	const pure = [
		{ package: "harness", binary: "replay", test: "every_cut_resumes" },
		{ package: "daemon", binary: "serve", test: "parses" },
	];
	expect(stressFilterset([hold, replay], pure)).toBe(
		"(binary_id(daemon::hold) + binary_id(harness::replay))" +
			" - (binary_id(harness::replay) & test(=every_cut_resumes))",
	);
});
