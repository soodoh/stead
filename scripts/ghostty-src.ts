#!/usr/bin/env bun
// Prints the path of the Ghostty Zig source that the locked libghostty-vt-sys builds, downloading
// the release once per machine into ${XDG_CACHE_HOME:-~/.cache}/stead. The version and SHA-256 come
// from its build.rs, so they are pinned in one place. stdout carries only the path.
// Usage: bun scripts/ghostty-src.ts (or `mise run ghostty-src`)
import {
	existsSync,
	mkdirSync,
	mkdtempSync,
	readFileSync,
	renameSync,
	rmSync,
	writeFileSync,
} from "node:fs";
import { homedir } from "node:os";
import { dirname, isAbsolute, join } from "node:path";

type Release = { version: string; sha256: string };

export const parseRelease = (buildRs: string): Release => {
	const constant = (name: string, value: string): string => {
		// rustfmt puts a long value on the line after the `=`.
		const pattern = `^\\s*const ${name}: &str =\\s*"(${value})";`;
		const found = new RegExp(pattern, "m").exec(buildRs)?.[1];
		if (found === undefined) {
			throw new Error(`no ${name} in libghostty-vt-sys's build.rs`);
		}
		return found;
	};
	return {
		version: constant("GHOSTTY_VERSION", '[^"/]+'),
		sha256: constant("GHOSTTY_TARBALL_SHA256", "[0-9a-f]{64}"),
	};
};

export const fetchSource = async (
	{ version, sha256 }: Release,
	cache: string,
	url: string,
): Promise<string> => {
	const unpackedName = `libghostty-vt-${version}`;
	const releaseDir = join(cache, `ghostty-${version}-${sha256}`);
	const source = join(releaseDir, unpackedName);
	if (existsSync(source)) return source;

	// Everything happens beside the release's directory and is renamed into place, so nobody sees a
	// partial copy.
	mkdirSync(cache, { recursive: true });
	const temporary = mkdtempSync(join(cache, ".ghostty-"));
	try {
		console.error(`ghostty-src: downloading ${url}`);
		const response = await fetch(url, {
			signal: AbortSignal.timeout(120_000),
		});
		if (!response.ok) {
			throw new Error(`downloading ${url}: HTTP ${response.status}`);
		}
		const bytes = await response.bytes();
		const actual = new Bun.CryptoHasher("sha256").update(bytes).digest("hex");
		if (actual !== sha256) {
			throw new Error(
				`SHA-256 mismatch for ${url}: expected ${sha256}, got ${actual}`,
			);
		}
		const archive = join(temporary, "release.tar.gz");
		writeFileSync(archive, bytes);
		const unpacked = join(temporary, "unpacked");
		mkdirSync(unpacked);
		const tar = Bun.spawnSync(["tar", "-xzf", archive, "-C", unpacked], {
			stdio: ["ignore", "ignore", "inherit"],
		});
		if (tar.exitCode !== 0) throw new Error(`tar could not unpack ${url}`);
		if (!existsSync(join(unpacked, unpackedName, "build.zig"))) {
			throw new Error(`${url} holds no ${unpackedName}/build.zig`);
		}
		try {
			renameSync(unpacked, releaseDir);
		} catch (error) {
			// Another run may have put its copy there first.
			if (!existsSync(source)) throw error;
		}
		return source;
	} finally {
		rmSync(temporary, { recursive: true, force: true });
	}
};

// The build.rs of the libghostty-vt-sys that Cargo.lock names. Cargo fetches it if it has to.
const lockedBuildRs = (): string => {
	const cargo = Bun.spawnSync(
		["cargo", "metadata", "--format-version", "1", "--locked"],
		{ cwd: join(import.meta.dir, ".."), stdio: ["ignore", "pipe", "inherit"] },
	);
	if (cargo.exitCode !== 0) throw new Error("cargo metadata failed");
	const { packages } = JSON.parse(cargo.stdout.toString()) as {
		packages: { name: string; manifest_path: string }[];
	};
	const sys = packages.find(({ name }) => name === "libghostty-vt-sys");
	if (sys === undefined) {
		throw new Error("libghostty-vt-sys is not in the Cargo dependency graph");
	}
	return readFileSync(join(dirname(sys.manifest_path), "build.rs"), "utf8");
};

if (import.meta.main) {
	try {
		const release = parseRelease(lockedBuildRs());
		const xdg = process.env.XDG_CACHE_HOME ?? "";
		// The XDG spec ignores a relative path, which here would also land in the worktree.
		const cacheHome = isAbsolute(xdg) ? xdg : join(homedir(), ".cache");
		const url = `https://release.files.ghostty.org/libghostty-vt/${release.version}/libghostty-vt-${release.version}.tar.gz`;
		console.log(await fetchSource(release, join(cacheHome, "stead"), url));
	} catch (error) {
		console.error(
			`ghostty-src: ${error instanceof Error ? error.message : error}`,
		);
		process.exit(1);
	}
}
