import type { Build } from "@stead/client";

declare const __STEAD_BUILD_VERSION__: string | undefined;
declare const __STEAD_BUILD_GIT_SHA__: string | undefined;

/** The build identity this web UI bundle was compiled with (injected by `build.ts`). */
export const APP_BUILD: Build = {
	version:
		typeof __STEAD_BUILD_VERSION__ === "string"
			? __STEAD_BUILD_VERSION__
			: "0.0.0",
	git_sha:
		typeof __STEAD_BUILD_GIT_SHA__ === "string"
			? __STEAD_BUILD_GIT_SHA__
			: "unknown",
};

/** Whether two protocol `Build` identities match exactly. */
export function buildsEqual(a: Build, b: Build): boolean {
	return a.version === b.version && a.git_sha === b.git_sha;
}
