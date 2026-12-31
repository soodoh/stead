/** The bytes that lowercase hex spells. */
export function fromHex(hex: string): Uint8Array<ArrayBuffer> {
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

/** Whether `signature` is that of `message` by the key pair of `publicKey`, both in hex. */
export async function verifies(
	publicKey: string,
	signature: string,
	message: Uint8Array<ArrayBuffer>,
): Promise<boolean> {
	const key = await crypto.subtle.importKey(
		"raw",
		fromHex(publicKey),
		"Ed25519",
		true,
		["verify"],
	);
	return crypto.subtle.verify("Ed25519", key, fromHex(signature), message);
}
