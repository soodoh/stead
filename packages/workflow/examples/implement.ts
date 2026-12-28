// Implements one issue: an agent writes the change in a Worktree, the Run opens the pull request,
// a second agent reviews it, and the owner decides whether it merges.
import {
	agent,
	ask,
	env,
	exec,
	fs,
	os,
	path,
	pr,
	projects,
	quota,
	s,
	sleep,
	step,
	stop,
	subject,
	tags,
	threads,
	title,
	within,
	workflow,
	worktrees,
} from "stead";
import { claim } from "./_lib/claims.ts";
import { output } from "./_lib/commands.ts";
import {
	implementationSchema,
	issueSchema,
	reviewSchema,
} from "./_lib/schemas.ts";

/** A Harness profile whose account has quota left in every window, or `null`. */
async function freeProfile(): Promise<string | null> {
	const records = await quota();
	const free = records.find((record) =>
		record.windows.every((window) => window.used < window.limit),
	);
	return free?.profiles[0] ?? null;
}

export default workflow(
	"implement",
	{
		payload: issueSchema,
		returns: s.object({ prUrl: s.string(), merged: s.boolean() }),
		concurrency: 3,
		resumeAfter: ["5 minutes", "30 minutes"],
		asks: {
			clarify: "The agent has a question",
			merge: "Ready to merge",
		},
		onEnd: async (issue, { id, outcome, reason }) => {
			await step("clean up", { returns: s.null() }, async () => {
				const entry = claim(issue.repo, issue.number);
				const held = await entry.get();
				if (held?.runId === id) {
					if (held.worktreePath !== undefined) {
						await worktrees.remove(held.worktreePath);
					}
					await entry.delete();
				}
				console.log(`Run ${id} ${outcome}: ${reason ?? "no reason"}`);
				return null;
			});
		},
	},
	async (issue, run) => {
		await title(`${issue.repo}#${issue.number}: ${issue.title}`);
		await tags(["implement", issue.repo]);
		await subject(issue.url);

		const project = await step("project", { returns: s.string() }, () =>
			projects.resolve(issue.repo),
		);

		// Routed before the Pool, so a wait for quota doesn't hold up the repository.
		const routed = { returns: s.nullable(s.string()) };
		let profile = await step("route", routed, freeProfile);
		if (profile === null) {
			await sleep("wait for quota", "30 minutes");
			profile = await step("route again", routed, freeProfile);
		}

		return within(`implement:${issue.repo}`, { limit: 1 }, async () => {
			const worktree = await step(
				"worktree",
				{ returns: s.object({ path: s.string(), branch: s.string() }) },
				async () => {
					const made = await worktrees.create({
						project,
						base: "main",
						branch: `issue-${issue.number}`,
						fetch: true,
					});
					await claim(issue.repo, issue.number).set({
						runId: run.id,
						worktreePath: made.path,
					});
					return made;
				},
			);

			// Without `returns`, the value is the agent's last message.
			const plan = await agent("plan", {
				brief: `Plan the change for ${issue.url}.`,
				project,
				plan: true,
				workspace: { checkout: true },
			});

			const first = await agent("implement", {
				brief: `Implement ${issue.url} and commit your work.\n\n${plan.value}`,
				returns: implementationSchema,
				project,
				profile: profile ?? undefined,
				model: env.IMPLEMENT_MODEL,
				effort: "high",
				options: { fast: false },
				access: "full",
				workspace: { worktreePath: worktree.path },
				title: `Implement #${issue.number}`,
				links: [issue.url],
				timeout: "90 minutes",
				quiet: "2 minutes",
			});

			let implementation = first.value;
			if (implementation.outcome === "needs_info") {
				const answer = await ask("clarify", {
					kind: "clarify",
					title: implementation.question,
					choices: [
						{
							value: "answer",
							description: "Answer in the reason",
							requireReason: true,
						},
						"give up",
					],
					links: [{ label: "Issue", url: issue.url }],
					data: { branch: worktree.branch },
					timeout: "7 days",
				});
				if (answer?.choice !== "answer") {
					stop("The agent's question went unanswered");
				}
				const next = await agent("continue", {
					brief: answer.reason ?? "Use your best judgment.",
					returns: implementationSchema,
					thread: first.thread,
					archive: false,
				});
				implementation = next.value;
			}
			if (implementation.outcome !== "implemented") {
				stop(implementation.question);
			}
			const { title: prTitle, summary, notes = [] } = implementation;

			const opened = await step.try(
				"open pull request",
				{
					returns: s.object({ url: s.string(), head: s.string() }),
					retry: { times: 3, backoff: "3 seconds" },
				},
				async () => {
					const cwd = worktree.path;
					await output("git", ["push", "-u", "origin", worktree.branch], {
						cwd,
					});
					// An earlier attempt may have opened it already.
					const existing = await exec(
						"gh",
						["pr", "view", worktree.branch, "--json", "url", "--jq", ".url"],
						{ cwd },
					);
					const url =
						existing.code === 0
							? existing.stdout.trim()
							: await output(
									"gh",
									["pr", "create", "--title", prTitle, "--body-file", "-"],
									{
										cwd,
										env: { GH_PROMPT_DISABLED: "1" },
										input: [summary, ...notes].join("\n\n"),
										timeout: "2 minutes",
									},
								);
					return {
						url,
						head: await output("git", ["rev-parse", "HEAD"], { cwd }),
					};
				},
			);
			if (opened.outcome === "failed") {
				stop(opened.reason);
			}
			const { url: prUrl, head } = opened.value;

			await step("link pull request", { returns: s.null() }, async () => {
				await threads.link(first.thread, prUrl);
				return null;
			});

			const checked = await pr.wait("checks", prUrl, {
				until: "checks",
				timeout: "90 minutes",
			});
			if (
				checked?.checks === "failing" ||
				checked?.mergeability !== "mergeable"
			) {
				stop("The pull request can't be merged as it is");
			}

			const guide = await step(
				"review guide",
				{ returns: s.string() },
				async () => {
					const file = path.resolve(project, "REVIEW.md");
					if (!(await fs.exists(file))) {
						return "";
					}
					const { isFile, size } = await fs.stat(file);
					return isFile && size < 10_000 ? fs.readText(file) : "";
				},
			);

			const review = await agent.try("review", {
				brief: `Review ${prUrl}.\n\n${guide}`,
				returns: reviewSchema,
				project,
				plan: true,
				access: "supervised",
				workspace: { worktree: { base: worktree.branch, fetch: true } },
				links: [prUrl],
			});
			if (review.outcome === "failed") {
				if (review.kind === "usage_limit") {
					stop(`Review is over quota until ${review.resetAt ?? "later"}`);
				}
				stop(review.reason);
			}

			await step("comment", { returns: s.null() }, async () => {
				await pr.comment(prUrl, review.value.reason ?? "No findings.");
				return null;
			});

			const approval = await ask("merge", {
				kind: "merge",
				title: `Merge ${prTitle}?`,
				choices: ["merge", "leave open"],
				links: [{ label: "Pull request", url: prUrl }],
				data: {
					verdict: review.value.verdict,
					files: path.relative(os.homedir(), worktree.path),
				},
			});
			if (approval?.choice !== "merge") {
				const number = Number(prUrl.split("/").at(-1));
				const closed = await pr.wait(
					"closed",
					{ repo: issue.repo, number },
					{ until: "closed", timeout: "7 days" },
				);
				return { prUrl, merged: closed?.state === "merged" };
			}

			await step("squash merge", { returns: s.null() }, async () => {
				await pr.merge(prUrl, { method: "squash", head });
				return null;
			});
			const merged = await pr.wait("merged", prUrl, {
				until: "merged",
				timeout: "10 minutes",
			});
			const lesson = await agent.try("lesson", {
				brief: "In one sentence, what would have made this easier?",
				thread: first.thread,
			});
			if (lesson.outcome === "done") {
				await step("log the lesson", { returns: s.null() }, () => {
					console.log(lesson.value);
					return null;
				});
			}
			return { prUrl, merged: merged?.state === "merged" };
		});
	},
);
