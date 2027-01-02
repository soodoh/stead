import { readFileSync, rmSync } from "node:fs";
import { join, resolve } from "node:path";
import tailwind from "bun-plugin-tailwind";

const webRoot = import.meta.dir;
const repoRoot = resolve(webRoot, "../..");

function readWorkspaceVersion(): string {
	const cargoToml = readFileSync(join(repoRoot, "Cargo.toml"), "utf8");
	const parsed = Bun.TOML.parse(cargoToml) as {
		workspace?: { package?: { version?: unknown } };
	};
	const version = parsed.workspace?.package?.version;
	if (typeof version === "string" && version.length > 0) {
		return version;
	}
	const pkg = JSON.parse(
		readFileSync(join(repoRoot, "package.json"), "utf8"),
	) as { version?: unknown };
	return typeof pkg.version === "string" && pkg.version.length > 0
		? pkg.version
		: "0.0.0";
}

function readGitSha(): string {
	const fromEnv = process.env.STEAD_GIT_SHA?.trim();
	if (fromEnv !== undefined && fromEnv.length > 0) {
		return fromEnv;
	}
	const git = Bun.spawnSync(["git", "rev-parse", "HEAD"], { cwd: repoRoot });
	if (git.success) {
		const sha = git.stdout.toString().trim();
		if (sha.length > 0) {
			return sha;
		}
	}
	return "unknown";
}

/** Builds the web UI into `outdir`, which it empties first. */
export async function buildWeb(outdir: string): Promise<void> {
	rmSync(outdir, { recursive: true, force: true });

	const result = await Bun.build({
		entrypoints: [join(webRoot, "src/index.html")],
		outdir,
		publicPath: "/",
		minify: true,
		// Keeps what is only ever `import()`ed, such as code highlighting, in chunks of its own.
		splitting: true,
		naming: {
			chunk: "assets/[name]-[hash].[ext]",
			asset: "assets/[name]-[hash].[ext]",
		},
		plugins: [tailwind],
		define: {
			__STEAD_BUILD_VERSION__: JSON.stringify(readWorkspaceVersion()),
			__STEAD_BUILD_GIT_SHA__: JSON.stringify(readGitSha()),
		},
		throw: false,
	});

	if (!result.success) {
		throw new AggregateError(result.logs, "the web UI failed to build");
	}
}

if (import.meta.main) {
	await buildWeb(join(webRoot, "dist"));
}
