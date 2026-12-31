import {
	type DeviceKeyStore,
	type DeviceSigner,
	generateDeviceKeyPair,
	webCryptoSigner,
} from "./device-key.ts";
import type { Ulid } from "./generated/protocol.ts";

/** An Environment that this browser has paired with. */
export interface EnvironmentEntry {
	readonly name: string;
	/** The id that a `server_hello` must carry to come from this Environment. */
	readonly environmentId: Ulid;
	/** The id of the Device that this browser is in this Environment. */
	readonly deviceId: Ulid;
	/** The URLs of its Routes, in the order to try them. */
	readonly routes: readonly `wss://${string}`[];
}

/** The Environments that this browser has paired with, in IndexedDB. */
export interface EnvironmentList {
	/** Every entry, ordered by Environment id. */
	list(): Promise<EnvironmentEntry[]>;
	/** Adds `entry`, in place of any other for the same Environment. */
	put(entry: EnvironmentEntry): Promise<void>;
}

/** What this browser keeps between visits, on one origin. */
export interface BrowserStorage {
	/** Holds the Device key as a `CryptoKey` that can't be exported. */
	readonly deviceKeys: DeviceKeyStore;
	readonly environments: EnvironmentList;
}

/** Options for `createBrowserStorage`. */
export interface BrowserStorageOptions {
	/** Defaults to `globalThis.indexedDB`. */
	indexedDB?: IndexedDbLike;
}

/** Subset of the browser `IDBFactory` API used for storage. */
export interface IndexedDbLike {
	open(name: string, version: number): OpenRequestLike;
}

interface RequestLike<T> {
	readonly result: T;
	readonly error: unknown;
	addEventListener(type: "success" | "error", listener: () => void): void;
}

interface OpenRequestLike extends RequestLike<DatabaseLike> {
	addEventListener(
		type: "success" | "error" | "upgradeneeded",
		listener: () => void,
	): void;
}

interface DatabaseLike {
	createObjectStore(name: string, options?: { keyPath: string }): unknown;
	transaction(
		storeName: string,
		mode: "readonly" | "readwrite",
	): TransactionLike;
	close(): void;
}

interface TransactionLike {
	readonly error: unknown;
	objectStore(name: string): ObjectStoreLike;
	addEventListener(type: "complete" | "abort", listener: () => void): void;
}

interface ObjectStoreLike {
	get(key: string): RequestLike<unknown>;
	getAll(): RequestLike<unknown[]>;
	put(value: unknown, key?: string): RequestLike<unknown>;
}

const DATABASE = "stead";
const DATABASE_VERSION = 1;
const DEVICE_KEYS = "device_keys";
/** The browser's one Device key in `DEVICE_KEYS`. */
const DEVICE_KEY = "device";
const ENVIRONMENTS = "environments";

/** Opens this browser's storage. The first use creates its database. */
export function createBrowserStorage(
	options?: BrowserStorageOptions,
): BrowserStorage {
	const indexedDB =
		options?.indexedDB ??
		(globalThis as { readonly indexedDB?: IndexedDbLike }).indexedDB;
	if (indexedDB === undefined) {
		throw new Error("IndexedDB is not available in this environment");
	}
	return {
		deviceKeys: new IndexedDbDeviceKeyStore(indexedDB),
		environments: new IndexedDbEnvironmentList(indexedDB),
	};
}

/**
 * The entry of the Serving Environment: the one with a Route to `pageOrigin`, which is the page's
 * `location.origin`.
 */
export function findServingEnvironment(
	entries: readonly EnvironmentEntry[],
	pageOrigin: string,
): EnvironmentEntry | undefined {
	return entries.find(({ routes }) =>
		routes.some(
			(route) =>
				URL.canParse(route) &&
				new URL(route.replace(/^wss:/, "https:")).origin === pageOrigin,
		),
	);
}

class IndexedDbDeviceKeyStore implements DeviceKeyStore {
	private readonly indexedDB: IndexedDbLike;

	constructor(indexedDB: IndexedDbLike) {
		this.indexedDB = indexedDB;
	}

	async load(): Promise<DeviceSigner | undefined> {
		const keys = await transact(
			this.indexedDB,
			DEVICE_KEYS,
			"readonly",
			(store) => store.get(DEVICE_KEY),
		);
		return keys === undefined
			? undefined
			: webCryptoSigner(keys as CryptoKeyPair);
	}

	async loadOrGenerate(): Promise<DeviceSigner> {
		const stored = await this.load();
		if (stored !== undefined) {
			return stored;
		}
		// A transaction doesn't outlast a wait for WebCrypto, so the key comes first. The
		// transaction then keeps a key that another tab has stored meanwhile.
		const { privateKey, publicKey } = await generateDeviceKeyPair();
		const fresh = { privateKey, publicKey };
		const existing = await transact(
			this.indexedDB,
			DEVICE_KEYS,
			"readwrite",
			(store) => {
				const get = store.get(DEVICE_KEY);
				get.addEventListener("success", () => {
					if (get.result === undefined) {
						store.put(fresh, DEVICE_KEY);
					}
				});
				return get;
			},
		);
		return webCryptoSigner((existing as CryptoKeyPair | undefined) ?? fresh);
	}
}

class IndexedDbEnvironmentList implements EnvironmentList {
	private readonly indexedDB: IndexedDbLike;

	constructor(indexedDB: IndexedDbLike) {
		this.indexedDB = indexedDB;
	}

	async list(): Promise<EnvironmentEntry[]> {
		const entries = await transact(
			this.indexedDB,
			ENVIRONMENTS,
			"readonly",
			(store) => store.getAll(),
		);
		return entries as EnvironmentEntry[];
	}

	async put(entry: EnvironmentEntry): Promise<void> {
		await transact(this.indexedDB, ENVIRONMENTS, "readwrite", (store) =>
			store.put(entry),
		);
	}
}

/**
 * Runs `use` in a transaction of its own, and gives the result of the request it returns once the
 * transaction is complete. Each one opens the database anew: a phone can drop the database
 * connections of a page that it suspends, and a held one would block a later version's upgrade.
 */
async function transact<T>(
	indexedDB: IndexedDbLike,
	storeName: string,
	mode: "readonly" | "readwrite",
	use: (store: ObjectStoreLike) => RequestLike<T>,
): Promise<T> {
	const db = await openDatabase(indexedDB);
	try {
		const transaction = db.transaction(storeName, mode);
		const done = new Promise<void>((resolve, reject) => {
			transaction.addEventListener("complete", resolve);
			// A request that fails aborts its transaction.
			transaction.addEventListener("abort", () => reject(transaction.error));
		});
		const request = use(transaction.objectStore(storeName));
		await done;
		return request.result;
	} finally {
		db.close();
	}
}

function openDatabase(indexedDB: IndexedDbLike): Promise<DatabaseLike> {
	return new Promise((resolve, reject) => {
		const request = indexedDB.open(DATABASE, DATABASE_VERSION);
		request.addEventListener("upgradeneeded", () => {
			request.result.createObjectStore(DEVICE_KEYS);
			request.result.createObjectStore(ENVIRONMENTS, {
				keyPath: "environmentId",
			});
		});
		request.addEventListener("success", () => resolve(request.result));
		request.addEventListener("error", () => reject(request.error));
	});
}
