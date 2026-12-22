import { describe, expect, test } from "bun:test";
import { newUuidV7 } from "../src/uuid.ts";

const UUID_V7_PATTERN =
	/^[0-9a-f]{8}-[0-9a-f]{4}-7[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/;

describe("newUuidV7", () => {
	test("formats a canonical lowercase RFC 9562 UUIDv7 embedding the millisecond timestamp", () => {
		// 2022-02-22T19:22:22.000Z = 0x017f22e279b0 (the RFC 9562 Appendix A.6 example timestamp)
		const tsMs = 0x017f_22e2_79b0;
		const id = newUuidV7(tsMs);
		expect(id).toMatch(UUID_V7_PATTERN);
		expect(id.startsWith("017f22e2-79b0-7")).toBe(true);
	});

	test("produces distinct ids across many calls", () => {
		const count = 10_000;
		const ids = new Set<string>();
		for (let i = 0; i < count; i++) {
			const id = newUuidV7();
			expect(id).toMatch(UUID_V7_PATTERN);
			ids.add(id);
		}
		expect(ids.size).toBe(count);
	});
});
