import { afterEach, beforeEach, expect, test } from "bun:test";
import {
	existsSync,
	mkdirSync,
	mkdtempSync,
	readdirSync,
	readFileSync,
	rmSync,
	writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { pathToFileURL } from "node:url";
import { fetchSource, parseRelease } from "./ghostty-src.ts";

const SHA256 =
	"e6bc7f1299b57c74c61fbf8d8a05cc102974d0a848731dae568bb7a362eee570";

// The shape of the lines in libghostty-vt-sys's build.rs.
const version = 'const GHOSTTY_VERSION: &str = "1.1.0";';
const hash = `    const GHOSTTY_TARBALL_SHA256: &str =\n        "${SHA256}";`;

test("the version and hash come from build.rs", () => {
	expect(parseRelease(`${version}\nmod vendored {\n${hash}\n}\n`)).toEqual({
		version: "1.1.0",
		sha256: SHA256,
	});
});

test("a build.rs without the version or the hash fails, naming it", () => {
	expect(() => parseRelease(hash)).toThrow("no GHOSTTY_VERSION in");
	expect(() => parseRelease(version)).toThrow("no GHOSTTY_TARBALL_SHA256 in");
});

let dir = "";
let tarball = "";
let sha256 = "";

beforeEach(() => {
	dir = mkdtempSync(join(tmpdir(), "ghostty-src-"));
	const source = join(dir, "release", "libghostty-vt-1.1.0");
	mkdirSync(source, { recursive: true });
	writeFileSync(join(source, "build.zig"), "// build\n");
	const archive = join(dir, "release.tar.gz");
	const tar = Bun.spawnSync([
		"tar",
		"-czf",
		archive,
		"-C",
		join(dir, "release"),
		"libghostty-vt-1.1.0",
	]);
	expect(tar.exitCode).toBe(0);
	tarball = pathToFileURL(archive).href;
	sha256 = new Bun.CryptoHasher("sha256")
		.update(readFileSync(archive))
		.digest("hex");
});

afterEach(() => rmSync(dir, { recursive: true, force: true }));

test("a release is unpacked once, under its version and hash", async () => {
	const cache = join(dir, "cache");
	const release = { version: "1.1.0", sha256 };
	const source = await fetchSource(release, cache, tarball);
	expect(source).toBe(
		join(cache, `ghostty-1.1.0-${sha256}`, "libghostty-vt-1.1.0"),
	);
	expect(readFileSync(join(source, "build.zig"), "utf8")).toBe("// build\n");
	// Nothing is at this URL, so only the cached copy can answer.
	const gone = pathToFileURL(join(dir, "gone.tar.gz")).href;
	expect(await fetchSource(release, cache, gone)).toBe(source);
	expect(readdirSync(cache)).toEqual([`ghostty-1.1.0-${sha256}`]);
});

test("a tarball with the wrong SHA-256 is rejected and leaves nothing", async () => {
	const cache = join(dir, "cache");
	const release = { version: "1.1.0", sha256: SHA256 };
	await expect(fetchSource(release, cache, tarball)).rejects.toThrow(
		`SHA-256 mismatch for ${tarball}: expected ${SHA256}, got ${sha256}`,
	);
	expect(existsSync(join(cache, `ghostty-1.1.0-${SHA256}`))).toBe(false);
	expect(readdirSync(cache)).toEqual([]);
});

test("runs at the same time all get the whole copy", async () => {
	const cache = join(dir, "cache");
	const release = { version: "1.1.0", sha256 };
	const sources = await Promise.all(
		[1, 2, 3].map(() => fetchSource(release, cache, tarball)),
	);
	expect(new Set(sources).size).toBe(1);
	expect(existsSync(join(sources[0] ?? "", "build.zig"))).toBe(true);
	expect(readdirSync(cache)).toEqual([`ghostty-1.1.0-${sha256}`]);
});
