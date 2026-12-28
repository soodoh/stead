// Implements one issue: an agent writes the change in a Worktree, the Run opens the pull request,
// a second agent reviews it, and the owner decides whether it merges.
import {
	agent,
	ask,
	exec,
	fs,
	os,
	path,
	paths,
	pr,
	projects,
	quota,
	s,
	sleep,
	step,
	stop,
	store,
	subject,
	tags,
	threads,
	title,
	within,
	workflow,
	worktrees,
} from "stead";
import {
	claimSchema,
	implementationSchema,
	issueSchema,
	reviewSchema,
} from "./_lib/schemas.ts";

const claimKey = (repo: string, number: number) => `claim/${repo}#${number}`;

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
				const claim = store.entry(
					claimKey(issue.repo, issue.number),
					claimSchema,
				);
				const held = await claim.get();
				if (held?.runId === id) {
					if (held.worktreePath !== undefined) {
						await worktrees.remove(held.worktreePath);
					}
					await claim.delete();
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

		return within(`implement:${issue.repo}`, { limit: 1 }, async () => {
			const profile = await step(
				"route",
				{ returns: s.nullable(s.string()) },
				async () => {
					const records = await quota();
					const free = records.find((record) =>
						record.windows.every((window) => window.used < window.limit),
					);
					return free?.profiles[0] ?? null;
				},
			);
			if (profile === null) {
				await sleep("wait for quota", "30 minutes");
			}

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
					await store
						.entry(claimKey(issue.repo, issue.number), claimSchema)
						.set({ runId: run.id, worktreePath: made.path });
					return made;
				},
			);

			const first = await agent("implement", {
				brief: `Implement ${issue.url} and commit your work.`,
				returns: implementationSchema,
				project,
				profile: profile ?? undefined,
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
					const folder = path.join(paths.state, "implement", run.id);
					await fs.mkdir(folder);
					const body = path.join(folder, "body.md");
					await fs.writeText(body, [summary, ...notes].join("\n\n"));

					await exec("git", ["push", "-u", "origin", worktree.branch], { cwd });
					const created = await exec(
						"gh",
						["pr", "create", "--title", prTitle, "--body-file", body],
						{ cwd, env: { GH_PROMPT_DISABLED: "1" }, timeout: "2 minutes" },
					);
					if (created.code !== 0) {
						throw new Error(created.stderr);
					}
					const head = await exec("git", ["rev-parse", "HEAD"], { cwd });
					return { url: created.stdout.trim(), head: head.stdout.trim() };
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
				workspace: { checkout: true },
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
				return { prUrl, merged: false };
			}

			await step("merge", { returns: s.null() }, async () => {
				await pr.merge(prUrl, { method: "squash", head });
				return null;
			});
			const merged = await pr.wait("merged", prUrl, {
				until: "merged",
				timeout: "10 minutes",
			});
			return { prUrl, merged: merged?.state === "merged" };
		});
	},
);
