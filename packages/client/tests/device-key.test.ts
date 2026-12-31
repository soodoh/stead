import { describe, expect, test } from "bun:test";
import { IDBFactory } from "fake-indexeddb";
import { createBrowserStorage } from "../src/browser-storage.ts";
import {
	type DeviceKeyStore,
	generateDeviceKeyPair,
	InMemoryDeviceKeyStore,
	webCryptoSigner,
} from "../src/index.ts";
import { importTestKey } from "./fixture-runner.ts";

const MESSAGE = new TextEncoder().encode("a challenge");

async function verifies(
	publicKey: string,
	signature: string,
	message: Uint8Array<ArrayBuffer>,
): Promise<boolean> {
	const bytes = (hex: string) => new Uint8Array(Buffer.from(hex, "hex"));
	const key = await crypto.subtle.importKey(
		"raw",
		bytes(publicKey),
		"Ed25519",
		true,
		["verify"],
	);
	return crypto.subtle.verify("Ed25519", key, bytes(signature), message);
}

test("signs as RFC 8032's test 1 does", async () => {
	const signer = await webCryptoSigner(
		await importTestKey(
			"9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60",
		),
	);
	expect(signer.publicKey).toBe(
		"d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a",
	);
	expect(await signer.sign(new Uint8Array())).toBe(
		"e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b",
	);
});

test("generates a private key that can't be exported", async () => {
	const { privateKey } = await generateDeviceKeyPair();
	expect(privateKey.extractable).toBe(false);
	await expect(crypto.subtle.exportKey("pkcs8", privateKey)).rejects.toThrow();
	await expect(crypto.subtle.exportKey("jwk", privateKey)).rejects.toThrow();
});

const STORES: Record<string, () => DeviceKeyStore> = {
	"in-memory": () => new InMemoryDeviceKeyStore(),
	browser: () =>
		createBrowserStorage({ indexedDB: new IDBFactory() }).deviceKeys,
};

for (const [name, createStore] of Object.entries(STORES)) {
	describe(`the ${name} Device key store`, () => {
		test("has no key until one is generated", async () => {
			const store = createStore();
			expect(await store.load()).toBeUndefined();
			const generated = await store.loadOrGenerate();
			expect((await store.load())?.publicKey).toBe(generated.publicKey);
		});

		test("generates a key that signs for the public key it gives", async () => {
			const { publicKey, sign } = await createStore().loadOrGenerate();
			expect(await verifies(publicKey, await sign(MESSAGE), MESSAGE)).toBe(
				true,
			);
		});

		test("keeps to one key, also when it is first asked for twice at once", async () => {
			const store = createStore();
			const [first, second] = await Promise.all([
				store.loadOrGenerate(),
				store.loadOrGenerate(),
			]);
			expect(second.publicKey).toBe(first.publicKey);
			expect((await store.loadOrGenerate()).publicKey).toBe(first.publicKey);
		});

		test("gives another store another key", async () => {
			const one = await createStore().loadOrGenerate();
			const other = await createStore().loadOrGenerate();
			expect(one.publicKey).not.toBe(other.publicKey);
		});
	});
}
