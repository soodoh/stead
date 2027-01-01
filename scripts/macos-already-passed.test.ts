import { afterEach, expect, setDefaultTimeout, test } from "bun:test";
import {
	chmodSync,
	mkdirSync,
	mkdtempSync,
	readFileSync,
	rmSync,
	writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { delimiter, dirname, join } from "node:path";
import { parseOsPaths } from "./check-os-paths.ts";

// Each test spawns multiple synchronous git subprocesses that can exceed Bun's default 5s timeout
// under host contention.
setDefaultTimeout(60_000);

const SCRIPT = join(import.meta.dir, "macos-already-passed.sh");
const REPOSITORY = "acme/widget";
const CI_YML = readFileSync(
	join(import.meta.dir, "../.github/workflows/ci.yml"),
	"utf8",
);
const { jobs: CI_JOBS } = Bun.YAML.parse(CI_YML) as {
	jobs: {
		scope: { steps: { id?: string; run?: string }[] };
		test: { "timeout-minutes": number };
	};
};
/** The OS-dependent file of the test repository. */
const OS_FILE = "src/os.rs";

const temporary: string[] = [];
afterEach(() => {
	for (const directory of temporary.splice(0)) {
		rmSync(directory, { recursive: true, force: true });
	}
});

const temporaryDirectory = (): string => {
	const directory = mkdtempSync(join(tmpdir(), "macos-already-passed-"));
	temporary.push(directory);
	return directory;
};

// `gh api <endpoint>`, answered from files. A head that no file describes has no runs.
const FAKE_GH = `#!/usr/bin/env bash
[[ $1 == api ]] || exit 2
file="$FAKE_API/$(printf '%s' "$2" | tr '/?&=' '____')"
if [[ -e $file ]]; then
  cat "$file"
elif [[ $2 == */workflows/ci.yml/runs\\?* && ! -e $file.fail ]]; then
  echo '{"total_count":0,"workflow_runs":[]}'
else
  echo "gh: Server Error (HTTP 502)" >&2
  exit 1
fi
`;

type Job = {
	name: string;
	conclusion: string | null;
	runner_name: string;
	started_at: string;
	completed_at: string;
	steps: { name: string; conclusion: string }[];
};

let minutes = 0;
const at = (minute: number): string =>
	new Date(Date.UTC(2026, 11, 1, 0, minute)).toISOString().replace(".000", "");

/** A macOS job as the jobs API lists it, later than every job made before it. */
const macosJob = (
	conclusion: string,
	{
		ran = 10,
		runner = "GitHub Actions 1",
		steps = [{ name: "Run tests", conclusion }],
	}: { ran?: number; runner?: string; steps?: Job["steps"] } = {},
): Job => {
	const start = minutes;
	minutes += ran + 1;
	return {
		name: "Test (macos-latest)",
		conclusion,
		runner_name: runner,
		started_at: at(start),
		completed_at: at(start + ran),
		steps,
	};
};
const passed = (): Job => macosJob("success");
const failed = (): Job => macosJob("failure");
// GitHub cancels a job that no runner takes after 15 minutes.
const noRunner = (): Job =>
	macosJob("cancelled", { ran: 15, runner: "", steps: [] });

/** The jobs of a CI run that someone started by hand, not of the PR's own run. */
const byHand = (...jobs: Job[]) => ({ byHand: jobs });
/** A CI run's jobs. */
type CiRun = Job[] | ReturnType<typeof byHand>;

/** Where the fake `gh` finds its answer for `endpoint`. */
const responseName = (endpoint: string): string =>
	endpoint.replace(/[/?&=]/g, "_");

/** A repository with a PR that changes OS-dependent code, and a fake of its Actions API. */
const pullRequest = () => {
	const root = temporaryDirectory();
	const repository = join(root, "repository");
	const api = join(root, "api");
	const bin = join(root, "bin");
	for (const directory of [repository, api, bin]) mkdirSync(directory);
	writeFileSync(join(bin, "gh"), FAKE_GH);
	chmodSync(join(bin, "gh"), 0o755);
	// Without the caller's git settings, which could point git at another repository.
	const env: Record<string, string | undefined> = {
		...Object.fromEntries(
			Object.entries(process.env).filter(([name]) => !name.startsWith("GIT_")),
		),
		GIT_CONFIG_GLOBAL: "/dev/null",
		GIT_CONFIG_NOSYSTEM: "1",
		GIT_AUTHOR_NAME: "Test",
		GIT_AUTHOR_EMAIL: "test@example.com",
		GIT_COMMITTER_NAME: "Test",
		GIT_COMMITTER_EMAIL: "test@example.com",
		PATH: `${bin}${delimiter}${process.env.PATH}`,
		FAKE_API: api,
		GITHUB_REPOSITORY: REPOSITORY,
	};

	const git = (...args: string[]): string => {
		const result = Bun.spawnSync(["git", ...args], { cwd: repository, env });
		if (!result.success) {
			throw new Error(`git ${args.join(" ")}: ${result.stderr.toString()}`);
		}
		return result.stdout.toString().trim();
	};
	const write = (files: Record<string, string>) => {
		for (const [file, text] of Object.entries(files)) {
			mkdirSync(dirname(join(repository, file)), { recursive: true });
			writeFileSync(join(repository, file), text);
		}
		git("add", "--all");
	};
	const commit = (files: Record<string, string>): string => {
		write(files);
		git("commit", "--quiet", "--allow-empty", "--message", "change");
		return git("rev-parse", "HEAD");
	};

	git("init", "--quiet", "--initial-branch=main");
	commit({ [OS_FILE]: "one\ntwo\nthree\n", "src/lib.rs": "lib\n" });
	git("switch", "--quiet", "--create", "pr");
	const first = commit({ [OS_FILE]: "one\ntwo\nthree\nfrom the PR\n" });

	const respond = (endpoint: string, body: unknown) => {
		writeFileSync(
			join(api, responseName(endpoint)),
			typeof body === "string" ? body : JSON.stringify(body),
		);
	};
	const runsEndpoint = (head: string) =>
		`repos/${REPOSITORY}/actions/workflows/ci.yml/runs?head_sha=${head}&per_page=100`;
	const jobsEndpoint = (run: number) =>
		`repos/${REPOSITORY}/actions/runs/${run}/jobs?filter=all&per_page=100`;
	let runs = 0;
	const checkoutMergeCommit = () => {
		git("switch", "--quiet", "--detach", "main");
		git("merge", "--quiet", "--no-ff", "--no-edit", "pr");
	};

	return {
		repository,
		bin,
		env,
		git,
		write,
		commit,
		/** The PR's first head. */
		first,
		respond,
		/** Makes the API fail for `endpoint`. */
		fail: (endpoint: string) => {
			const file = join(api, responseName(endpoint));
			rmSync(file);
			writeFileSync(`${file}.fail`, "");
		},
		runsEndpoint,
		jobsEndpoint,
		/** Gives `head` one CI run for each list of jobs. */
		ran: (head: string, ...ciRuns: CiRun[]) => {
			const listed = ciRuns.map((run) => {
				const jobs = Array.isArray(run) ? run : run.byHand;
				runs += 1;
				respond(jobsEndpoint(runs), { total_count: jobs.length, jobs });
				const event = Array.isArray(run) ? "pull_request" : "workflow_dispatch";
				return { id: runs, event };
			});
			respond(runsEndpoint(head), {
				total_count: listed.length,
				workflow_runs: listed,
			});
		},
		/** Commits `files` to the base. */
		advanceBase: (files: Record<string, string>): string => {
			git("switch", "--quiet", "main");
			const sha = commit(files);
			git("switch", "--quiet", "pr");
			return sha;
		},
		/** Merges the base into the PR, as a base update does. */
		updateBranch: (): string => {
			git("merge", "--quiet", "--no-ff", "--no-edit", "main");
			return git("rev-parse", "HEAD");
		},
		checkoutMergeCommit,
		/** Checks out the PR's merge commit and runs the script, as the scope job does. */
		run: (osPaths = [OS_FILE]) => {
			checkoutMergeCommit();
			const result = Bun.spawnSync(["bash", SCRIPT, ...osPaths], {
				cwd: repository,
				env,
			});
			return {
				code: result.exitCode,
				stdout: result.stdout.toString(),
				stderr: result.stderr.toString(),
			};
		},
	};
};

test("a base update after macOS passed skips macOS", () => {
	const pr = pullRequest();
	pr.ran(pr.first, [passed()]);
	pr.advanceBase({ "src/lib.rs": "newer\n" });
	pr.updateBranch();

	expectSkip(pr.run(), pr.first);
});

/** Expects the script to say that macOS runs, for `reason`. */
const expectMacos = (
	{ code, stdout }: { code: number | null; stdout: string },
	reason: string,
) => {
	expect(stdout).toContain("macOS runs: ");
	expect(stdout).toContain(reason);
	expect(code).toBe(1);
};

/** Expects the script to skip macOS because it passed on `head`. */
const expectSkip = (
	{ code, stdout }: { code: number | null; stdout: string },
	head: string,
) => {
	expect(stdout).toContain(`macOS passed on ${head}`);
	expect(code).toBe(0);
};

/** A PR whose first head has `jobs`, updated from a base that left OS-dependent code alone. */
const updatedOnce = (...ciRuns: CiRun[]) => {
	const pr = pullRequest();
	pr.ran(pr.first, ...ciRuns);
	pr.advanceBase({ "src/lib.rs": "newer\n" });
	const update = pr.updateBranch();
	return { ...pr, update };
};

test.each([
	["has no macOS job", () => []],
	["has a failed macOS job", () => [failed()]],
	["has a cancelled macOS job", () => [macosJob("cancelled", { ran: 2 })]],
	["has a macOS job that no runner took", () => [noRunner()]],
	["has a skipped macOS job", () => [macosJob("skipped", { steps: [] })]],
])("macOS runs when the only earlier head %s", (_, jobs) => {
	expectMacos(updatedOnce(jobs()).run(), "macOS");
});

// What a head's job says when it neither passed nor failed: nothing, so the head before it decides.
test.each([
	["a cancelled macOS job", () => [macosJob("cancelled", { ran: 2 })]],
	["a macOS job that no runner took", () => [noRunner()]],
	["a skipped macOS job", () => [macosJob("skipped", { steps: [] })]],
	["no macOS job", () => []],
])("a base update with %s is passed over", (_, jobs) => {
	const pr = updatedOnce([passed()]);
	pr.ran(pr.update, jobs());
	pr.advanceBase({ "src/lib.rs": "newest\n" });
	pr.updateBranch();

	expectSkip(pr.run(), pr.first);
});

test.each([
	["failed", () => failed()],
	[
		"was cancelled at the test job's time limit",
		() => macosJob("cancelled", { ran: CI_JOBS.test["timeout-minutes"] }),
	],
	[
		"was cancelled after a step failed",
		() =>
			macosJob("cancelled", {
				steps: [{ name: "Run tests", conclusion: "failure" }],
			}),
	],
	["timed out", () => macosJob("timed_out")],
])("macOS runs when it %s on a head in between", (_, job) => {
	const pr = updatedOnce([passed()]);
	pr.ran(pr.update, [job()]);
	pr.advanceBase({ "src/lib.rs": "newest\n" });
	pr.updateBranch();

	expectMacos(pr.run(), `macOS failed on ${pr.update}`);
});

test("macOS runs when it failed on the current head", () => {
	const pr = updatedOnce([passed()]);
	pr.ran(pr.update, [failed()]);

	expectMacos(pr.run(), `macOS failed on ${pr.update}`);
});

test("macOS runs when only the current head passed it", () => {
	const pr = pullRequest();
	pr.ran(pr.first, [passed()]);

	expectMacos(pr.run(), "isn't a merge of the base");
});

test("the latest macOS job of a head counts, over all its runs", () => {
	const rerun = updatedOnce([failed()], [passed()]);
	expectSkip(rerun.run(), rerun.first);

	const broke = updatedOnce([passed(), failed()]);
	expectMacos(broke.run(), `macOS failed on ${broke.first}`);
});

test("a macOS failure in a run by hand counts", () => {
	const pr = updatedOnce([passed()]);
	pr.ran(pr.update, byHand(failed()));

	expectMacos(pr.run(), `macOS failed on ${pr.update}`);
});

test("a macOS pass in a run by hand isn't a pass of the PR", () => {
	const pr = updatedOnce(byHand(passed()));

	expectMacos(pr.run(), "isn't a merge of the base");
});

test("several base updates in a row are compared with the head that passed", () => {
	const pr = updatedOnce([passed()]);
	pr.advanceBase({ "src/lib.rs": "newest\n" });
	pr.updateBranch();
	pr.advanceBase({ "src/lib.rs": "newest still\n" });
	pr.updateBranch();

	expectSkip(pr.run(), pr.first);
});

test("macOS runs when an earlier update brought in OS-dependent code", () => {
	const pr = pullRequest();
	pr.ran(pr.first, [passed()]);
	pr.advanceBase({ [OS_FILE]: "from the base\none\ntwo\nthree\n" });
	pr.updateBranch();
	// Only the latest update leaves OS-dependent code alone.
	pr.advanceBase({ "src/lib.rs": "newer\n" });
	pr.updateBranch();

	expectMacos(pr.run(), "the base gained changes to OS-dependent code");
});

test("macOS runs when the base changed OS-dependent code and changed it back", () => {
	const pr = pullRequest();
	pr.ran(pr.first, [passed()]);
	pr.advanceBase({ [OS_FILE]: "changed\ntwo\nthree\n" });
	pr.advanceBase({ [OS_FILE]: "one\ntwo\nthree\n" });

	// macOS may have tested the PR on the base between the two.
	pr.updateBranch();

	expectMacos(pr.run(), "the base gained changes to OS-dependent code");
});

test("OS-dependent code that the passing head already had doesn't count", () => {
	const pr = pullRequest();
	pr.advanceBase({ [OS_FILE]: "from the base\none\ntwo\nthree\n" });
	const merged = pr.updateBranch();
	pr.ran(merged, [passed()]);
	pr.advanceBase({ "src/lib.rs": "newer\n" });
	pr.updateBranch();

	expectSkip(pr.run(), merged);
});

test("macOS runs after a commit that isn't a merge", () => {
	const pr = pullRequest();
	pr.ran(pr.first, [passed()]);
	const fix = pr.commit({ "src/lib.rs": "a fix\n" });

	expectMacos(pr.run(), `${fix}, made since macOS last passed`);
});

test("macOS runs after a merge that changes more than the merge", () => {
	const pr = pullRequest();
	pr.ran(pr.first, [passed()]);
	pr.advanceBase({ "src/lib.rs": "newer\n" });
	pr.git("merge", "--quiet", "--no-ff", "--no-commit", "main");
	const merge = pr.commit({ "src/extra.rs": "slipped in\n" });

	expectMacos(pr.run(), `${merge} isn't a clean merge`);
});

test("macOS runs after a merge that resolved a conflict", () => {
	const pr = pullRequest();
	pr.ran(pr.first, [passed()]);
	pr.advanceBase({ [OS_FILE]: "one\ntwo\nthree\nfrom the base\n" });
	expect(() => pr.git("merge", "--quiet", "--no-ff", "main")).toThrow();
	const merge = pr.commit({ [OS_FILE]: "one\ntwo\nthree\nresolved\n" });
	// The PR's merge commit then has no conflict.
	expectMacos(pr.run(), `${merge} isn't a clean merge`);
});

test("macOS runs after a merge of a branch other than the base", () => {
	const pr = pullRequest();
	pr.ran(pr.first, [passed()]);
	pr.git("switch", "--quiet", "--create", "other", "main");
	pr.commit({ "src/other.rs": "other\n" });
	pr.git("switch", "--quiet", "pr");
	pr.git("merge", "--quiet", "--no-ff", "--no-edit", "other");
	const merge = pr.git("rev-parse", "HEAD");

	expectMacos(pr.run(), `${merge} merges a commit that isn't on the base`);
});

type Listing = "runs" | "jobs";
/** The endpoint that lists the first head's runs, or the jobs of its run. */
const listingEndpoint = (
	pr: ReturnType<typeof pullRequest>,
	what: Listing,
): string => (what === "runs" ? pr.runsEndpoint(pr.first) : pr.jobsEndpoint(1));

test.each([
	["the runs can't be listed", "runs"],
	["a run's jobs can't be listed", "jobs"],
] as const)("macOS runs when %s", (_, what) => {
	const pr = updatedOnce([passed()]);
	pr.fail(listingEndpoint(pr, what));

	expectMacos(pr.run(), "couldn't read the CI runs");
});

test.each([
	["runs", { total_count: 101, workflow_runs: [{ id: 1 }] }],
	["jobs", { total_count: 101, jobs: [] }],
	["runs", "not JSON"],
	["jobs", "not JSON"],
	["runs", { message: "Server Error" }],
	["jobs", { message: "Server Error" }],
] as const)(
	"macOS runs when the listing of %s is incomplete: %j",
	(what, body) => {
		const pr = updatedOnce([passed()]);
		pr.respond(listingEndpoint(pr, what), body);

		expectMacos(pr.run(), "couldn't read the CI runs");
	},
);

test("macOS runs when git can't read the history", () => {
	const pr = updatedOnce([passed()]);
	const tree = pr.git("rev-parse", `${pr.first}^{tree}`);
	rmSync(join(pr.repository, ".git/objects", tree.slice(0, 2), tree.slice(2)));
	pr.advanceBase({ "src/lib.rs": "newest\n" });

	const { code } = pr.run();

	expect(code).not.toBe(0);
});

/**
 * Runs the scope job's step from ci.yml on a PR that changes `file`, which macOS passed and which was
 * then updated from the base. Returns the operating systems it chose.
 */
const chooseTestOs = (
	event: string,
	file: string,
	job = passed(),
): string[] => {
	const step = CI_JOBS.scope.steps.find(({ id }) => id === "scope")?.run ?? "";
	const pr = pullRequest();
	// The step fails unless every path it lists exists.
	const listed = parseOsPaths(CI_YML);
	pr.git("switch", "--quiet", "main");
	pr.commit({
		...Object.fromEntries(listed.map((path) => [path, ""])),
		"scripts/macos-already-passed.sh": readFileSync(SCRIPT, "utf8"),
	});
	pr.git("switch", "--quiet", "pr");
	pr.updateBranch();
	const head = pr.commit({ [file]: "changed by the PR\n" });
	pr.ran(head, [job]);
	pr.advanceBase({ "src/lib.rs": "newer\n" });
	pr.updateBranch();
	pr.checkoutMergeCommit();
	// macOS has no `timeout`.
	if (Bun.which("timeout") === null) {
		writeFileSync(join(pr.bin, "timeout"), '#!/bin/sh\nshift\nexec "$@"\n');
		chmodSync(join(pr.bin, "timeout"), 0o755);
	}
	const output = join(pr.bin, "output");
	// As GitHub runs a step's script.
	const result = Bun.spawnSync(["bash", "-e", "-c", step], {
		cwd: pr.repository,
		env: { ...pr.env, EVENT: event, GITHUB_OUTPUT: output },
	});
	expect(result.stderr.toString()).not.toContain("::error::");
	expect(result.exitCode).toBe(0);
	const testOs = /^test-os=(.*)$/m.exec(readFileSync(output, "utf8"))?.[1];
	return JSON.parse(testOs ?? "");
};

const LINUX = ["ubuntu-latest"];
const BOTH = ["ubuntu-latest", "macos-latest"];
/** A path in ci.yml's os_paths. */
const LISTED = "crates/stead-cli/src/editor.rs";

test.each([
	["a PR that macOS passed", "pull_request", LISTED, passed, LINUX],
	["a PR that macOS failed", "pull_request", LISTED, failed, BOTH],
	["a PR that no runner took", "pull_request", LISTED, noRunner, BOTH],
	["a PR without OS-dependent code", "pull_request", "a.md", failed, LINUX],
	["a push", "push", LISTED, failed, LINUX],
	["a run by hand", "workflow_dispatch", LISTED, passed, BOTH],
])("the scope job tests %s", (_, event, file, job, os) => {
	expect(chooseTestOs(event, file, job())).toEqual(os);
});
