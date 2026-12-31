import { describe, expect, test } from "bun:test";
import { IDBFactory } from "fake-indexeddb";
import {
	createBrowserStorage,
	type EnvironmentEntry,
	findServingEnvironment,
} from "../src/browser-storage.ts";

const DOCKER_HOST: EnvironmentEntry = {
	name: "docker-host",
	environmentId: "01ARZ3NDEKTSV4RRFFQ69G5FAV",
	deviceId: "01KCRT0000DEVC000000000001",
	routes: ["wss://stead.example.com", "wss://10.0.0.7:8443/ws"],
};
const MAC: EnvironmentEntry = {
	name: "work-mac",
	environmentId: "01KCRT0000ENVB000000000002",
	deviceId: "01KCRT0000DEVC000000000002",
	routes: ["wss://mac.example.com:8443"],
};

interface RawRequest<T> {
	readonly result: T;
	readonly error: unknown;
	onsuccess: (() => void) | null;
	onerror: (() => void) | null;
}

interface RawDatabase {
	readonly objectStoreNames: Iterable<string>;
	transaction(store: string): {
		objectStore(store: string): { getAll(): RawRequest<unknown[]> };
	};
	close(): void;
}

function resultOf<T>(request: RawRequest<T>): Promise<T> {
	return new Promise((resolve, reject) => {
		request.onsuccess = () => resolve(request.result);
		request.onerror = () => reject(request.error);
	});
}

/** Every value in every database of `indexedDB`, whatever its layout. */
async function everythingIn(indexedDB: {
	databases(): Promise<{ name: string }[]>;
	open(name: string): RawRequest<RawDatabase>;
}): Promise<unknown[]> {
	const found: unknown[] = [];
	for (const { name } of await indexedDB.databases()) {
		const db = await resultOf(indexedDB.open(name));
		for (const store of db.objectStoreNames) {
			const request = db.transaction(store).objectStore(store).getAll();
			found.push(...(await resultOf(request)));
		}
		db.close();
	}
	return found;
}

describe("the Device key in IndexedDB", () => {
	test("survives a reload and still signs", async () => {
		const indexedDB = new IDBFactory();
		const before = await createBrowserStorage({
			indexedDB,
		}).deviceKeys.loadOrGenerate();
		const message = new TextEncoder().encode("a challenge");
		const signature = await before.sign(message);

		const after = await createBrowserStorage({ indexedDB }).deviceKeys.load();
		expect(after?.publicKey).toBe(before.publicKey);
		// Ed25519 is deterministic, so the same key makes the same signature.
		expect(await after?.sign(message)).toBe(signature);
	});

	test("is stored as a CryptoKey that can't be exported", async () => {
		const indexedDB = new IDBFactory();
		await createBrowserStorage({ indexedDB }).deviceKeys.loadOrGenerate();
		const [stored, ...others] = (await everythingIn(
			indexedDB,
		)) as CryptoKeyPair[];
		expect(others).toEqual([]);
		expect(stored?.privateKey).toBeInstanceOf(CryptoKey);
		expect(stored?.privateKey.extractable).toBe(false);
	});

	test("is the same in two tabs that both generate one at once", async () => {
		const indexedDB = new IDBFactory();
		const [one, other] = await Promise.all([
			createBrowserStorage({ indexedDB }).deviceKeys.loadOrGenerate(),
			createBrowserStorage({ indexedDB }).deviceKeys.loadOrGenerate(),
		]);
		expect(other.publicKey).toBe(one.publicKey);
	});
});

describe("the Environment list in IndexedDB", () => {
	test("keeps its entries across a reload, with their Routes in order", async () => {
		const indexedDB = new IDBFactory();
		const { environments } = createBrowserStorage({ indexedDB });
		expect(await environments.list()).toEqual([]);
		await environments.put(DOCKER_HOST);
		await environments.put(MAC);

		const reloaded = createBrowserStorage({ indexedDB }).environments;
		expect(await reloaded.list()).toEqual([DOCKER_HOST, MAC]);
	});

	test("replaces the entry of an Environment that is paired again", async () => {
		const { environments } = createBrowserStorage({
			indexedDB: new IDBFactory(),
		});
		await environments.put(DOCKER_HOST);
		const again = { ...DOCKER_HOST, deviceId: MAC.deviceId };
		await environments.put(again);
		expect(await environments.list()).toEqual([again]);
	});

	test("reports a value it can't store", async () => {
		const { environments } = createBrowserStorage({
			indexedDB: new IDBFactory(),
		});
		const { environmentId: _, ...withoutId } = DOCKER_HOST;
		await expect(
			environments.put(withoutId as EnvironmentEntry),
		).rejects.toThrow();
		expect(await environments.list()).toEqual([]);
	});
});

describe("the Serving Environment", () => {
	const entries = [DOCKER_HOST, MAC];

	test.each([
		["https://stead.example.com", DOCKER_HOST],
		["https://10.0.0.7:8443", DOCKER_HOST],
		["https://mac.example.com:8443", MAC],
	])("of %s is the entry with a Route there", (origin, entry) => {
		expect(findServingEnvironment(entries, origin)).toBe(entry);
	});

	test.each([
		"https://mac.example.com",
		"https://example.com",
		"http://stead.example.com",
	])("of %s is none of the entries", (origin) => {
		expect(findServingEnvironment(entries, origin)).toBeUndefined();
	});

	test("matches a Route that spells out the default port or capital letters", () => {
		const entry: EnvironmentEntry = {
			...MAC,
			routes: ["wss://Mac.Example.com:443/ws"],
		};
		expect(findServingEnvironment([entry], "https://mac.example.com")).toBe(
			entry,
		);
	});
});

test("says so when there is no IndexedDB", () => {
	expect(() => createBrowserStorage()).toThrow("IndexedDB is not available");
});
