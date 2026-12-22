import type { UuidV7 } from "./generated/protocol.ts";

const HEX = Array.from({ length: 256 }, (_, byte) =>
	byte.toString(16).padStart(2, "0"),
);

/**
 * Generates a fresh UUIDv7 (RFC 9562): 48-bit Unix time in milliseconds, version 7,
 * 12 random bits, RFC 9562 variant (`10`), and 62 random bits, formatted as
 * lowercase hyphenated hex.
 */
export function newUuidV7(nowMs: number = Date.now()): UuidV7 {
	const bytes = new Uint8Array(16);
	crypto.getRandomValues(bytes);

	const clamped = Math.max(0, Math.floor(nowMs));
	// Write the low 48 bits of `clamped` big-endian into bytes[0..6].
	let remaining = clamped;
	for (let i = 5; i >= 0; i--) {
		bytes[i] = remaining % 256;
		remaining = Math.floor(remaining / 256);
	}

	// Set version (0111) in the high nibble of byte 6, and variant (10) in the top two bits of byte 8.
	bytes[6] = ((bytes[6] ?? 0) & 0x0f) | 0x70;
	bytes[8] = ((bytes[8] ?? 0) & 0x3f) | 0x80;

	return (
		`${HEX[bytes[0] ?? 0]}${HEX[bytes[1] ?? 0]}${HEX[bytes[2] ?? 0]}${HEX[bytes[3] ?? 0]}-` +
		`${HEX[bytes[4] ?? 0]}${HEX[bytes[5] ?? 0]}-` +
		`${HEX[bytes[6] ?? 0]}${HEX[bytes[7] ?? 0]}-` +
		`${HEX[bytes[8] ?? 0]}${HEX[bytes[9] ?? 0]}-` +
		`${HEX[bytes[10] ?? 0]}${HEX[bytes[11] ?? 0]}${HEX[bytes[12] ?? 0]}${HEX[bytes[13] ?? 0]}${HEX[bytes[14] ?? 0]}${HEX[bytes[15] ?? 0]}`
	);
}
