import { describe, expect, test } from "bun:test";
import { type Build, DEAD_AFTER_MS, PROTOCOL_MAJOR } from "@stead/client";
import { normalizeRouteUrl, readSessionStorage } from "../src/connections.ts";
import {
	act,
	FakeSteady,
	fireEvent,
	InMemorySessionStorage,
	makeNeedsYouRecord,
	renderApp,
	TEST_BUILD,
	TEST_ORIGIN,
	TestClock,
	waitFor,
	within,
} from "./harness.tsx";

const ENV_SERVING = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
const ENV_SECONDARY = "01KCRT0000ENVB000000000002";

function makeServingSteady() {
	return new FakeSteady({
		name: "docker-host",
		environmentId: ENV_SERVING,
		routes: [`wss://${new URL(TEST_ORIGIN).host}`],
	});
}

describe("URL routing", () => {
	test("routes to /pair when no Environment is paired", async () => {
		const app = await renderApp({ url: "/threads" });

		await app.screen.findByRole("heading", { level: 1, name: /pair/i });
		expect(app.currentPath()).toBe("/pair");
	});

	test("preserves /pair when already on /pair with no paired Environment", async () => {
		const app = await renderApp({ url: "/pair#env=abc&code=ABCD1234" });

		await app.screen.findByRole("heading", { level: 1, name: /pair/i });
		expect(app.currentPath()).toBe("/pair#env=abc&code=ABCD1234");
	});

	test("renders /needs-you View", async () => {
		const serving = makeServingSteady();
		const app = await renderApp({
			environments: [serving],
			url: "/needs-you",
		});
		await serving.acceptAndSyncIndex([]);

		await app.screen.findByRole("heading", { level: 1, name: "Needs you" });
	});

	test("renders /needs-you/<env>/<record> with the record reference", async () => {
		const serving = makeServingSteady();
		const app = await renderApp({
			environments: [serving],
			url: `/needs-you/${ENV_SERVING}/rec-42`,
		});
		await serving.acceptAndSyncIndex([]);

		await app.screen.findByRole("heading", { level: 1, name: /needs you/i });
		expect(app.screen.getByText(new RegExp(ENV_SERVING))).toBeTruthy();
		expect(app.screen.getByText(/rec-42/)).toBeTruthy();
	});

	test("renders /threads View", async () => {
		const serving = makeServingSteady();
		const app = await renderApp({ environments: [serving], url: "/threads" });
		await serving.acceptAndSyncIndex([]);

		await app.screen.findByRole("heading", { level: 1, name: "Threads" });
	});

	test("renders /e/<env>/t/<thread> without ?item= and shows side-by-side thread list", async () => {
		const serving = makeServingSteady();
		const app = await renderApp({
			environments: [serving],
			url: `/e/${ENV_SECONDARY}/t/thr-42`,
		});
		await serving.acceptAndSyncIndex([]);

		await app.screen.findByRole("heading", { level: 1, name: /conversation/i });
		expect(app.screen.getByText(new RegExp(ENV_SECONDARY))).toBeTruthy();
		expect(app.screen.getByText(/thr-42/)).toBeTruthy();
		expect(app.screen.queryByText(/^Item:/)).toBeNull();
		expect(
			app.screen.getByRole("complementary", { name: "Threads" }),
		).toBeTruthy();
	});

	test("renders /e/<env>/t/<thread> with ?item= and navigates back to /threads", async () => {
		const serving = makeServingSteady();
		const app = await renderApp({
			environments: [serving],
			url: `/e/${ENV_SECONDARY}/t/thr-99?item=itm-7`,
		});
		await serving.acceptAndSyncIndex([]);

		await app.screen.findByRole("heading", { level: 1, name: /conversation/i });
		expect(app.screen.getByText(new RegExp(ENV_SECONDARY))).toBeTruthy();
		expect(app.screen.getByText(/thr-99/)).toBeTruthy();
		expect(app.screen.getByText(/itm-7/)).toBeTruthy();
		expect(
			app.screen.getByRole("complementary", { name: "Threads" }),
		).toBeTruthy();

		fireEvent.click(app.screen.getByRole("button", { name: /threads/i }));
		await app.screen.findByRole("heading", { level: 1, name: "Threads" });
		expect(app.currentPath()).toBe("/threads");
	});

	test("renders /pair View when Environments are already paired", async () => {
		const serving = makeServingSteady();
		const app = await renderApp({ environments: [serving], url: "/pair" });
		await serving.acceptAndSyncIndex([]);

		await app.screen.findByRole("heading", { level: 1, name: /pair/i });
	});

	test("renders /browser View", async () => {
		const serving = makeServingSteady();
		const app = await renderApp({ environments: [serving], url: "/browser" });
		await serving.acceptAndSyncIndex([]);

		await app.screen.findByRole("heading", { level: 1, name: "This browser" });
	});

	test("bottom navigation switches between Needs you, Threads and This browser", async () => {
		const serving = makeServingSteady();
		const app = await renderApp({ environments: [serving], url: "/threads" });
		await serving.acceptAndSyncIndex([]);

		const nav = app.screen.getByRole("navigation", { name: "Primary" });
		expect(
			within(nav)
				.getByRole("link", { name: /threads/i })
				.getAttribute("aria-current"),
		).toBe("page");

		fireEvent.click(within(nav).getByRole("link", { name: /needs you/i }));
		await app.screen.findByRole("heading", { level: 1, name: "Needs you" });
		expect(app.currentPath()).toBe("/needs-you");
		expect(
			within(nav)
				.getByRole("link", { name: /needs you/i })
				.getAttribute("aria-current"),
		).toBe("page");

		fireEvent.click(within(nav).getByRole("link", { name: /this browser/i }));
		await app.screen.findByRole("heading", { level: 1, name: "This browser" });
		expect(app.currentPath()).toBe("/browser");
		expect(
			within(nav)
				.getByRole("link", { name: /this browser/i })
				.getAttribute("aria-current"),
		).toBe("page");
	});
});

describe("home route (/) and Needs you count", () => {
	test("/ waits for initial sync and opens /threads when no Needs you records are pending", async () => {
		const serving = makeServingSteady();
		const app = await renderApp({ environments: [serving], url: "/" });

		// Does not flash Threads before the initial index snapshot arrives.
		expect(
			app.screen.queryByRole("heading", { level: 1, name: "Threads" }),
		).toBeNull();

		const { connection, subscriptionId } = await serving.acceptAndSyncIndex([]);

		await app.screen.findByRole("heading", { level: 1, name: "Threads" });
		expect(app.currentPath()).toBe("/threads");
		const nav = app.screen.getByRole("navigation", { name: "Primary" });
		expect(
			within(nav)
				.getByRole("link", { name: /threads/i })
				.getAttribute("aria-current"),
		).toBe("page");
		expect(
			within(nav).getByRole("link", { name: /needs you/i }).textContent,
		).toBe("Needs you");

		// A Needs you record arriving later updates the count without yanking the user off /threads.
		connection.sendIndexChange(
			subscriptionId,
			{
				type: "upsert",
				record: makeNeedsYouRecord("ny-later", { title: "Allow edit?" }),
			},
			{ epoch: "01KCRT0000EP0CH00000000001", seq: 1 },
		);

		const needsLink = within(nav).getByRole("link", { name: /needs you/i });
		expect(within(needsLink).getByText("1")).toBeTruthy();
		expect(app.currentPath()).toBe("/threads");
		expect(
			app.screen.getByRole("heading", { level: 1, name: "Threads" }),
		).toBeTruthy();
	});

	test("/ opens /needs-you when pending records exist and sums counts across Environments", async () => {
		const serving = makeServingSteady();
		const workMac = new FakeSteady({
			name: "work-mac",
			environmentId: ENV_SECONDARY,
			routes: ["wss://mac.example.test"],
		});
		const app = await renderApp({
			environments: [serving, workMac],
			url: "/",
		});

		const s1 = await serving.acceptAndSyncIndex([
			makeNeedsYouRecord("ny-1", { title: "Approve cargo test" }),
		]);
		const s2 = await workMac.acceptAndSyncIndex([
			makeNeedsYouRecord("ny-2", { title: "Answer question" }),
			makeNeedsYouRecord("ny-3", { title: "Resume held run" }),
		]);

		await app.screen.findByRole("heading", { level: 1, name: "Needs you" });
		expect(app.currentPath()).toBe("/needs-you");
		const nav = app.screen.getByRole("navigation", { name: "Primary" });
		const needsLink = within(nav).getByRole("link", { name: /needs you/i });
		expect(needsLink.getAttribute("aria-current")).toBe("page");
		expect(within(needsLink).getByText("3")).toBeTruthy();

		// Clearing every pending record clears the badge without forcibly leaving /needs-you.
		s1.connection.sendIndexChange(
			s1.subscriptionId,
			{ type: "delete", kind: "needs_you", key: "ny-1" },
			{ epoch: "01KCRT0000EP0CH00000000001", seq: 2 },
		);
		s2.connection.sendIndexChange(
			s2.subscriptionId,
			{ type: "delete", kind: "needs_you", key: "ny-2" },
			{ epoch: "01KCRT0000EP0CH00000000001", seq: 3 },
		);
		s2.connection.sendIndexChange(
			s2.subscriptionId,
			{ type: "delete", kind: "needs_you", key: "ny-3" },
			{ epoch: "01KCRT0000EP0CH00000000001", seq: 4 },
		);

		await waitFor(() => {
			expect(needsLink.textContent).toBe("Needs you");
		});
		expect(app.currentPath()).toBe("/needs-you");
		expect(
			app.screen.getByRole("heading", { level: 1, name: "Needs you" }),
		).toBeTruthy();
	});

	test("/ opens /needs-you when welcome and a pending snapshot arrive before connected is drained", async () => {
		const serving = makeServingSteady();
		const app = await renderApp({ environments: [serving], url: "/" });

		const conn = await serving.acceptConnection();
		conn.send({
			type: "server_hello",
			protocol_major: PROTOCOL_MAJOR,
			build: TEST_BUILD,
			environment_id: ENV_SERVING,
			capabilities: [],
			nonce: "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f",
		});
		const hello = await conn.nextControlFrame();
		expect(hello.type).toBe("hello");

		// Deliver welcome, subscribed, and the pending snapshot synchronously so React flushes
		// while `pumpEvents` has not yet drained the async `connected` event.
		act(() => {
			conn.send({ type: "welcome" });
			conn.respond(1, { type: "subscribed" });
			conn.sendIndexSnapshot(1, [
				makeNeedsYouRecord("ny-burst", { title: "Approve fast burst" }),
			]);
		});

		// Must not settle or redirect to /threads before `connected` is drained.
		expect(app.store.getSnapshot().initialSyncSettled).toBe(false);
		expect(app.currentPath()).toBe("/");

		// Flush the queued `connected` microtask; `/` now settles to `/needs-you`.
		await act(async () => {
			await Promise.resolve();
		});

		await app.screen.findByRole("heading", { level: 1, name: "Needs you" });
		expect(app.currentPath()).toBe("/needs-you");
		const nav = app.screen.getByRole("navigation", { name: "Primary" });
		expect(
			within(within(nav).getByRole("link", { name: /needs you/i })).getByText(
				"1",
			),
		).toBeTruthy();
	});

	test("/ opens /threads even when one Environment is offline and the other has no pending items", async () => {
		const serving = makeServingSteady();
		const offlineSteady = new FakeSteady({
			name: "lab-box",
			environmentId: ENV_SECONDARY,
			routes: ["wss://lab.example.test"],
			offline: true,
		});
		const app = await renderApp({
			environments: [serving, offlineSteady],
			url: "/",
		});

		await serving.acceptAndSyncIndex([]);

		await app.screen.findByRole("heading", { level: 1, name: "Threads" });
		expect(app.currentPath()).toBe("/threads");
	});
});

describe("browser storage error handling", () => {
	test("renders Browser storage unavailable when storage creation throws synchronously", async () => {
		const app = await renderApp({
			url: "/",
			storage: () => {
				throw new Error("IndexedDB is not available in this environment");
			},
		});

		await app.screen.findByRole("heading", {
			level: 1,
			name: "Browser storage unavailable",
		});
		expect(
			app.screen.getByText("IndexedDB is not available in this environment"),
		).toBeTruthy();
	});

	test("readSessionStorage returns undefined when browser blocks sessionStorage access", () => {
		const blockedWindow = {
			get sessionStorage(): never {
				throw new Error("SecurityError: storage is disabled");
			},
		};
		expect(readSessionStorage(blockedWindow)).toBeUndefined();
		expect(readSessionStorage(undefined)).toBeUndefined();
	});
});

describe("Environment connection states and chips", () => {
	test("shows Connecting before welcome and Connected after welcome", async () => {
		const serving = makeServingSteady();
		const app = await renderApp({ environments: [serving], url: "/threads" });

		const chip = app.screen.getByRole("status");
		expect(chip.textContent).toContain("docker-host");
		expect(chip.textContent).toContain("Connecting");

		await serving.acceptAndSyncIndex([]);

		await waitFor(() => {
			expect(app.screen.getByRole("status").textContent).toContain("Connected");
		});
	});

	test("constrains the Environments container and long chips to prevent viewport overflow", async () => {
		const unreachableSteady = new FakeSteady({
			name: "docker-host",
			environmentId: ENV_SERVING,
			routes: [`wss://${new URL(TEST_ORIGIN).host}`],
			dialError: "This Device was revoked; pair again to reconnect",
		});
		const app = await renderApp({
			environments: [unreachableSteady],
			url: "/threads",
		});

		const section = app.screen.getByRole("region", { name: "Environments" });
		expect(section.className).toContain("min-w-0");
		expect(section.className).toContain("max-w-full");

		const chip = app.screen.getByRole("status");
		expect(chip.className).toContain("min-w-0");
		expect(chip.className).toContain("max-w-full");
		expect(chip.className).toContain("justify-start");
		expect(chip.className).toContain("overflow-hidden");
	});

	test("shows Offline with the last error when dialing fails, connection drops, or Steady closes", async () => {
		const serving = makeServingSteady();
		const unreachableDial = new FakeSteady({
			name: "lab-box",
			environmentId: ENV_SECONDARY,
			routes: ["wss://lab.example.test"],
			dialError: "WebSocket dial refused",
		});
		const app = await renderApp({
			environments: [serving, unreachableDial],
			url: "/threads",
		});

		const { connection } = await serving.acceptAndSyncIndex([]);

		await waitFor(() => {
			const chips = app.screen.getAllByRole("status");
			const labChip = chips.find((el) => el.textContent?.includes("lab-box"));
			expect(labChip?.textContent).toContain("Offline");
			expect(labChip?.textContent).toContain("WebSocket dial refused");
		});

		connection.close("stopped_on_request");
		await waitFor(() => {
			const chips = app.screen.getAllByRole("status");
			const dockerChip = chips.find((el) =>
				el.textContent?.includes("docker-host"),
			);
			expect(dockerChip?.textContent).toContain("Offline");
			expect(dockerChip?.textContent).toContain("Steady stopped");
		});
	});

	test("replaces a pre-welcome close error with the newer error on a subsequent reconnect failure", async () => {
		const clock = new TestClock(1_000);
		const steady = makeServingSteady();
		const app = await renderApp({
			environments: [steady],
			url: "/threads",
			clock,
			backoff: { initialMs: 500, maxMs: 500, jitter: 0 },
		});

		// Steady sends `close` during handshake (before `welcome`) and closes the socket.
		const conn = await steady.acceptConnection();
		await act(async () => {
			conn.close("stopped_on_request");
			await Promise.resolve();
		});
		await waitFor(() => {
			const chip = app.screen.getByRole("status");
			expect(chip.textContent).toContain("Offline");
			expect(chip.textContent).toContain("Steady stopped");
		});

		// The next reconnect attempt fails with a fresh dial error that must replace the stale close reason.
		steady.setDialError("Connection refused on retry");
		await clock.advanceBy(500);

		await waitFor(() => {
			const chip = app.screen.getByRole("status");
			expect(chip.textContent).toContain("Offline");
			expect(chip.textContent).toContain("Connection refused on retry");
			expect(chip.textContent).not.toContain("Steady stopped");
		});
	});

	test("shows Offline with error when a connected socket drops without a close frame", async () => {
		const serving = makeServingSteady();
		const app = await renderApp({ environments: [serving], url: "/threads" });
		const { connection } = await serving.acceptAndSyncIndex([]);

		await waitFor(() => {
			expect(app.screen.getByRole("status").textContent).toContain("Connected");
		});

		connection.close();
		await waitFor(() => {
			const chip = app.screen.getByRole("status");
			expect(chip.textContent).toContain("Offline");
			expect(chip.textContent).toContain("Connection lost");
		});
	});

	test("shows Offline on handshake timeout or malformed pre-welcome frame", async () => {
		const clock = new TestClock(1_000);
		const hanging = makeServingSteady();
		const app1 = await renderApp({
			environments: [hanging],
			url: "/threads",
			clock,
		});

		// Accept transport but never send server_hello; advance past DEAD_AFTER_MS.
		await hanging.acceptConnection();
		expect(app1.screen.getByRole("status").textContent).toContain("Connecting");

		await clock.advanceBy(DEAD_AFTER_MS);

		await waitFor(() => {
			const chip = app1.screen.getByRole("status");
			expect(chip.textContent).toContain("Offline");
			expect(chip.textContent).toMatch(/timed out/i);
		});
		app1.unmount();

		// Malformed JSON frame before welcome triggers protocol_error + close.
		const broken = makeServingSteady();
		const app2 = await renderApp({
			environments: [broken],
			url: "/threads",
		});
		const conn = await broken.acceptConnection();
		conn.sendRaw("{not valid json");

		await waitFor(() => {
			const chip = app2.screen.getByRole("status");
			expect(chip.textContent).toContain("Offline");
		});
	});

	test("shows Offline with reason and detaches reconnect listeners on unreachable and device_revoked", async () => {
		let detachedCount = 0;
		const serving = makeServingSteady();
		const wrongEnv = new FakeSteady({
			name: "impostor",
			environmentId: ENV_SECONDARY,
			routes: ["wss://impostor.example.test"],
		});
		const app = await renderApp({
			environments: [serving, wrongEnv],
			url: "/threads",
			attachReconnect: () => () => {
				detachedCount++;
			},
		});

		await serving.acceptAndReject({ type: "device_revoked" });

		const wrongConn = await wrongEnv.acceptConnection();
		wrongConn.send({
			type: "server_hello",
			protocol_major: 0,
			build: wrongEnv.build,
			environment_id: "01KCRT0000OTHER00000000099",
			capabilities: [],
			nonce: "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f",
		});

		await waitFor(() => {
			const chips = app.screen.getAllByRole("status");
			const dockerChip = chips.find((el) =>
				el.textContent?.includes("docker-host"),
			);
			expect(dockerChip?.textContent).toContain("Offline");
			expect(dockerChip?.textContent).toMatch(/revoked/i);

			const impostorChip = chips.find((el) =>
				el.textContent?.includes("impostor"),
			);
			expect(impostorChip?.textContent).toContain("Offline");
			expect(impostorChip?.textContent).toContain("01KCRT0000OTHER00000000099");
			expect(detachedCount).toBe(2);
		});
	});

	test("shows Mismatched with the side to upgrade for build_mismatch and major_mismatch", async () => {
		const olderSteady = new FakeSteady({
			name: "old-mac",
			environmentId: "01KCRT0000ENVC000000000001",
			routes: ["wss://old-mac.example.test"],
		});
		const newerSteady = new FakeSteady({
			name: "new-mac",
			environmentId: "01KCRT0000ENVC000000000002",
			routes: ["wss://new-mac.example.test"],
		});
		const sameVersionSteady = new FakeSteady({
			name: "dev-mac",
			environmentId: "01KCRT0000ENVC000000000003",
			routes: ["wss://dev-mac.example.test"],
		});
		const majorMismatchSteady = new FakeSteady({
			name: "v2-mac",
			environmentId: "01KCRT0000ENVC000000000004",
			routes: ["wss://v2-mac.example.test"],
		});

		const app = await renderApp({
			environments: [
				olderSteady,
				newerSteady,
				sameVersionSteady,
				majorMismatchSteady,
			],
			url: "/threads",
		});

		await olderSteady.acceptAndReject({
			type: "build_mismatch",
			server_build: {
				version: "0.0.1",
				git_sha: "1111111111111111111111111111111111111111",
			},
			upgrade: "server",
		});
		await newerSteady.acceptAndReject({
			type: "build_mismatch",
			server_build: {
				version: "0.2.0",
				git_sha: "2222222222222222222222222222222222222222",
			},
			upgrade: "client",
		});
		await sameVersionSteady.acceptAndReject({
			type: "build_mismatch",
			server_build: {
				version: "0.1.0",
				git_sha: "3333333333333333333333333333333333333333",
			},
			upgrade: "either",
		});
		await majorMismatchSteady.acceptAndReject({ type: "major_mismatch" });

		await waitFor(() => {
			const chips = app.screen.getAllByRole("status");
			const byName = (name: string) =>
				chips.find((el) => el.textContent?.includes(name))?.textContent ?? "";

			expect(byName("old-mac")).toContain("Mismatched");
			expect(byName("old-mac")).toContain("Upgrade Steady");

			expect(byName("new-mac")).toContain("Mismatched");
			expect(byName("new-mac")).toContain("Upgrade app");

			expect(byName("dev-mac")).toContain("Mismatched");
			expect(byName("dev-mac")).toContain("Upgrade either");

			expect(byName("v2-mac")).toContain("Mismatched");
			expect(byName("v2-mac")).toContain("Protocol mismatch");
		});
		expect(app.reloadCount).toBe(0);
	});

	test("shows Offline when a transport closes before opening or the Device key is missing", async () => {
		const offlineSteady = new FakeSteady({
			name: "down-host",
			environmentId: ENV_SERVING,
			routes: [`wss://${new URL(TEST_ORIGIN).host}`],
			offline: true,
		});
		const app = await renderApp({
			environments: [offlineSteady],
			url: "/threads",
		});

		await waitFor(() => {
			const chip = app.screen.getByRole("status");
			expect(chip.textContent).toContain("down-host");
			expect(chip.textContent).toContain("Offline");
			expect(chip.textContent).toContain("Could not connect to Steady");
		});
		app.unmount();

		// Evicted Device key: Environment list still exists, but key store has no key.
		const serving = makeServingSteady();
		const appNoKey = await renderApp({
			environments: [serving],
			url: "/threads",
			keyStore: {
				load: async () => undefined,
				loadOrGenerate: async () => {
					throw new Error("should not generate key on launch");
				},
			},
		});
		await waitFor(() => {
			const chip = appNoKey.screen.getByRole("status");
			expect(chip.textContent).toContain("Offline");
			expect(chip.textContent).toMatch(/device key missing/i);
		});
	});

	test("normalizes Route URLs without a path to /ws", () => {
		expect(normalizeRouteUrl("wss://stead.example.com")).toBe(
			"wss://stead.example.com/ws",
		);
		expect(normalizeRouteUrl("wss://stead.example.com/")).toBe(
			"wss://stead.example.com/ws",
		);
		expect(normalizeRouteUrl("wss://10.0.0.7:8443/ws")).toBe(
			"wss://10.0.0.7:8443/ws",
		);
		expect(normalizeRouteUrl("wss://stead.example.com/custom/socket")).toBe(
			"wss://stead.example.com/custom/socket",
		);
		expect(normalizeRouteUrl("wss://stead.example.com/?x=1")).toBe(
			"wss://stead.example.com/?x=1",
		);
	});
});

describe("Serving Environment upgrade reload", () => {
	const NEWER_BUILD: Build = {
		version: "0.2.0",
		git_sha: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
	};
	const NEXT_BUILD: Build = {
		version: "0.3.0",
		git_sha: "cccccccccccccccccccccccccccccccccccccccc",
	};

	test("reloads once on Serving Environment build_mismatch and guards against loops", async () => {
		const sessionStorage = new InMemorySessionStorage();

		// First load: page runs TEST_BUILD, Serving Environment runs NEWER_BUILD -> reloads once.
		const serving1 = makeServingSteady();
		const app1 = await renderApp({
			environments: [serving1],
			url: "/threads",
			build: TEST_BUILD,
			sessionStorage,
		});
		await serving1.acceptAndReject({
			type: "build_mismatch",
			server_build: NEWER_BUILD,
			upgrade: "client",
		});

		await waitFor(() => {
			expect(app1.reloadCount).toBe(1);
		});
		app1.unmount();

		// Simulated reload where a stale cache still serves TEST_BUILD -> guard stops a second reload.
		const serving2 = makeServingSteady();
		const app2 = await renderApp({
			environments: [serving2],
			url: "/threads",
			build: TEST_BUILD,
			sessionStorage,
		});
		await serving2.acceptAndReject({
			type: "build_mismatch",
			server_build: NEWER_BUILD,
			upgrade: "client",
		});

		await waitFor(() => {
			const chip = app2.screen.getByRole("status");
			expect(chip.textContent).toContain("Mismatched");
			expect(chip.textContent).toContain("Upgrade app");
		});
		expect(app2.reloadCount).toBe(0);
	});

	test("does not reload when Serving Environment server_build matches the page build", async () => {
		const serving = makeServingSteady();
		const app = await renderApp({
			environments: [serving],
			url: "/threads",
			build: TEST_BUILD,
		});
		await serving.acceptAndReject({
			type: "build_mismatch",
			server_build: TEST_BUILD,
			upgrade: "either",
		});

		await waitFor(() => {
			expect(app.screen.getByRole("status").textContent).toContain(
				"Mismatched",
			);
		});
		expect(app.reloadCount).toBe(0);
	});

	test("clears the reload guard once the Serving Environment connects so a later upgrade reloads once", async () => {
		const sessionStorage = new InMemorySessionStorage();

		// First upgrade triggers a reload.
		const serving1 = makeServingSteady();
		const app1 = await renderApp({
			environments: [serving1],
			url: "/threads",
			build: TEST_BUILD,
			sessionStorage,
		});
		await serving1.acceptAndReject({
			type: "build_mismatch",
			server_build: NEWER_BUILD,
			upgrade: "client",
		});
		await waitFor(() => {
			expect(app1.reloadCount).toBe(1);
		});
		app1.unmount();

		// Reload succeeds with NEWER_BUILD and connects, clearing the guard.
		const serving2 = new FakeSteady({
			name: "docker-host",
			environmentId: ENV_SERVING,
			routes: [`wss://${new URL(TEST_ORIGIN).host}`],
			build: NEWER_BUILD,
		});
		const app2 = await renderApp({
			environments: [serving2],
			url: "/threads",
			build: NEWER_BUILD,
			sessionStorage,
		});
		await serving2.acceptAndSyncIndex([]);
		await waitFor(() => {
			expect(app2.screen.getByRole("status").textContent).toContain(
				"Connected",
			);
		});
		app2.unmount();

		// A later upgrade to NEXT_BUILD reloads once again.
		const serving3 = new FakeSteady({
			name: "docker-host",
			environmentId: ENV_SERVING,
			routes: [`wss://${new URL(TEST_ORIGIN).host}`],
			build: NEXT_BUILD,
		});
		const app3 = await renderApp({
			environments: [serving3],
			url: "/threads",
			build: NEWER_BUILD,
			sessionStorage,
		});
		await serving3.acceptAndReject({
			type: "build_mismatch",
			server_build: NEXT_BUILD,
			upgrade: "client",
		});
		await waitFor(() => {
			expect(app3.reloadCount).toBe(1);
		});
	});
});
