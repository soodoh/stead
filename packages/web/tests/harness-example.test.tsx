/**
 * Component-test harness documentation by example.
 *
 * Web UI component tests render the real React tree (`<App>`) inside happy-dom via Testing
 * Library, wired to the real `@stead/client` `Client` over `@stead/client`'s in-memory
 * transport and `InMemoryDeviceKeyStore`. Steady's side is scripted with generated protocol
 * frames (`ControlFrame`, `Request`, `ResponseBody`, `IndexRecord`, `IndexChange`), so every
 * test asserts on both what the user sees on screen and the exact wire frames sent.
 */
import { describe, expect, test } from "bun:test";
import { type ControlFrame, PROTOCOL_MAJOR } from "@stead/client";
import {
	act,
	FakeSteady,
	makeNeedsYouRecord,
	renderApp,
	TEST_BUILD,
	TEST_ORIGIN,
	waitFor,
	within,
} from "./harness.tsx";

const DOCKER_HOST_ID = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
const DEVICE_ID = "01KCRT0000DEVC000000000001";
const NONCE =
	"000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
const EPOCH = "01KCRT0000EP0CH00000000001";

describe("component-test harness example", () => {
	test("scripts Steady with generated frames, inspects request frames, and asserts on the UI", async () => {
		// 1. Define a fake Steady and render the app wired to it over the in-memory transport.
		const steady = new FakeSteady({
			name: "docker-host",
			environmentId: DOCKER_HOST_ID,
			deviceId: DEVICE_ID,
			routes: [`wss://${new URL(TEST_ORIGIN).host}`],
		});
		const app = await renderApp({
			environments: [steady],
			url: "/",
		});

		// Before Steady welcomes the client, the user sees the Connecting chip.
		expect(app.screen.getByRole("status").textContent).toContain("Connecting");

		// 2. Accept the connection and drive the protocol handshake with generated frames.
		const conn = await steady.acceptConnection();
		const serverHello: ControlFrame = {
			type: "server_hello",
			protocol_major: PROTOCOL_MAJOR,
			build: TEST_BUILD,
			environment_id: DOCKER_HOST_ID,
			capabilities: [],
			nonce: NONCE,
		};
		conn.send(serverHello);

		const clientHello = await conn.nextControlFrame();
		expect(clientHello.type).toBe("hello");
		if (clientHello.type !== "hello") {
			throw new Error("unreachable");
		}
		expect(clientHello.client_kind).toBe("web");
		expect(clientHello.build).toEqual(TEST_BUILD);
		expect(clientHello.auth.type).toBe("device");
		if (clientHello.auth.type === "device") {
			expect(clientHello.auth.device_id).toBe(DEVICE_ID);
			expect(clientHello.auth.signature).toMatch(/^[0-9a-f]{128}$/);
		}

		await act(async () => {
			conn.send({ type: "welcome" });
		});

		// 3. Assert on the exact request frame the app sends once connected: subscribing to the
		//    Environment index stream.
		const subscribeReq = await conn.nextRequest();
		expect(subscribeReq.body).toEqual({
			type: "subscribe",
			subscription_id: 1,
			stream: { type: "environment_index" },
		});
		expect(subscribeReq.client_request_id).toBeUndefined();

		// 4. Reply with a generated `subscribed` response and an initial snapshot containing
		//    one pending Needs you item.
		conn.respond(subscribeReq.id, { type: "subscribed" });
		conn.sendIndexSnapshot(
			1,
			[makeNeedsYouRecord("ny-1", { title: "Allow cargo test?" })],
			{ epoch: EPOCH, seq: 1 },
		);

		// 5. Assert on what the user sees: Connected chip, `/` opens `/needs-you`, badge `1`.
		await waitFor(() => {
			expect(app.screen.getByRole("status").textContent).toContain("Connected");
		});
		await app.screen.findByRole("heading", { level: 1, name: "Needs you" });
		expect(app.currentPath()).toBe("/needs-you");
		const nav = app.screen.getByRole("navigation", { name: "Primary" });
		const needsLink = within(nav).getByRole("link", { name: /needs you/i });
		expect(within(needsLink).getByText("1")).toBeTruthy();

		// 6. Send a live index deletion and verify the badge clears while staying on Needs you.
		conn.sendIndexChange(
			1,
			{ type: "delete", kind: "needs_you", key: "ny-1" },
			{ epoch: EPOCH, seq: 2 },
		);
		await waitFor(() => {
			expect(needsLink.textContent).toBe("Needs you");
		});
		expect(app.currentPath()).toBe("/needs-you");

		// 7. Send a follow-up protocol request through the store, assert on the wire frame,
		//    and verify the resolved response reaches the caller.
		const outcomePromise = app.store.request(DOCKER_HOST_ID, { type: "ping" });
		const pingReq = await conn.nextRequest();
		expect(pingReq.body).toEqual({ type: "ping" });
		conn.respond(pingReq.id, { type: "pong" });
		expect(await outcomePromise).toEqual({
			ok: true,
			result: { type: "pong" },
		});
	});
});
