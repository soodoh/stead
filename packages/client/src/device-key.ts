import type {
	DeviceName,
	Ed25519PublicKey,
	Ed25519Signature,
	Nonce,
	PairingCode,
	Ulid,
} from "./generated/protocol.ts";

/** Something that holds a Device's Ed25519 private key and can sign handshake challenges. */
export interface DeviceSigner {
	/** The Device's public key, as `pair` auth registers it. */
	readonly publicKey: Ed25519PublicKey;
	/** Signs `message` with the Device's private key. */
	sign(message: Uint8Array<ArrayBuffer>): Promise<Ed25519Signature>;
}

/**
 * Where a client keeps its one Device key, which every Environment it pairs with shares.
 * How a store holds the key, and whether the key can leave it, is the store's own business.
 */
export interface DeviceKeyStore {
	/** The stored Device key, or `undefined` if there is none (yet, or any more). */
	load(): Promise<DeviceSigner | undefined>;
	/** The stored Device key, or a fresh one that it stores first if there is none. */
	loadOrGenerate(): Promise<DeviceSigner>;
}

/** Makes a fresh Ed25519 key pair whose private key can't be exported. */
export async function generateDeviceKeyPair(): Promise<CryptoKeyPair> {
	const keys = await crypto.subtle.generateKey("Ed25519", false, [
		"sign",
		"verify",
	]);
	return keys as CryptoKeyPair;
}

/** A signer over a WebCrypto Ed25519 key pair, whose public key must be exportable. */
export async function webCryptoSigner({
	privateKey,
	publicKey,
}: CryptoKeyPair): Promise<DeviceSigner> {
	const raw = await crypto.subtle.exportKey("raw", publicKey);
	return {
		publicKey: toHex(raw),
		sign: async (message) =>
			toHex(await crypto.subtle.sign("Ed25519", privateKey, message)),
	};
}

/** A `DeviceKeyStore` that forgets its key with the page, for tests. */
export class InMemoryDeviceKeyStore implements DeviceKeyStore {
	private key: Promise<DeviceSigner> | undefined;

	async load(): Promise<DeviceSigner | undefined> {
		return this.key;
	}

	loadOrGenerate(): Promise<DeviceSigner> {
		this.key ??= generateDeviceKeyPair().then(webCryptoSigner);
		return this.key;
	}
}

/**
 * The bytes a paired Device signs for `device` auth. They must equal those of
 * `device_auth_challenge` in `stead-protocol`.
 */
export function deviceAuthChallenge(
	environmentId: Ulid,
	nonce: Nonce,
	deviceId: Ulid,
): Uint8Array<ArrayBuffer> {
	return challenge("stead-device-auth-v1", environmentId, nonce, deviceId);
}

/**
 * The bytes a new Device signs for `pair` auth. They must equal those of
 * `pair_auth_challenge` in `stead-protocol`.
 */
export function pairAuthChallenge(
	environmentId: Ulid,
	nonce: Nonce,
	code: PairingCode,
	publicKey: Ed25519PublicKey,
	deviceName: DeviceName,
): Uint8Array<ArrayBuffer> {
	return challenge(
		"stead-pair-auth-v1",
		environmentId,
		nonce,
		code,
		publicKey,
		deviceName,
	);
}

function challenge(
	domain: string,
	...fields: string[]
): Uint8Array<ArrayBuffer> {
	return new TextEncoder().encode([domain, ...fields].join("\n"));
}

function toHex(bytes: ArrayBuffer): string {
	return Array.from(new Uint8Array(bytes), (byte) =>
		byte.toString(16).padStart(2, "0"),
	).join("");
}
