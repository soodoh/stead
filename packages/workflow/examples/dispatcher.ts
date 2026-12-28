// Starts an implement Run for each issue that is ready, and cancels the Runs that a newer edit of
// an issue has replaced.
import {
	cancel,
	daily,
	env,
	every,
	exec,
	fetch,
	fs,
	hash,
	os,
	path,
	runs,
	s,
	skip,
	start,
	step,
	store,
	workflow,
} from "stead";
import {
	claimSchema,
	type Issue,
	issueSchema,
	tickSchema,
} from "./_lib/schemas.ts";
import implement from "./implement.ts";

export default workflow(
	"dispatcher",
	{
		payload: tickSchema,
		triggers: [
			every("1 minute"),
			daily("09:00", { weekdays: ["mon", "tue", "wed", "thu", "fri"] }),
		],
		resumeAfter: [],
	},
	async ({ scheduledAt }, run) => {
		const repo = env.DISPATCH_REPO;
		if (repo === undefined) {
			skip("DISPATCH_REPO is not set");
		}

		const issues = await step(
			"list issues",
			{
				returns: s.array(issueSchema),
				retry: { times: 3, backoff: "3 seconds" },
			},
			async () => {
				const listed = await exec(
					"gh",
					[
						"issue",
						"list",
						"--label",
						"ready-for-agent",
						"--json",
						"number,url,title,updatedAt",
					],
					{ cwd: os.homedir(), env: { GH_REPO: repo }, input: "" },
				);
				if (listed.code !== 0) {
					throw new Error(`gh exited with ${listed.signal ?? listed.code}`);
				}
				const rows: Omit<Issue, "repo">[] = JSON.parse(listed.stdout);
				return rows.map((row) => ({ ...row, repo }));
			},
		);

		const started = await step(
			"start runs",
			{ returns: s.array(s.string()) },
			async () => {
				const claims = await store.entries(`claim/${repo}#`, claimSchema);
				console.info(`${claims.length} issues are claimed`);

				const ids: string[] = [];
				for (const issue of issues) {
					const prefix = `${issue.repo}#${issue.number}/`;
					const key = `${prefix}${issue.updatedAt}`;
					const earlier = await runs({
						workflow: implement,
						keyPrefix: prefix,
						limit: 50,
					});
					for (const older of earlier) {
						if (older.key !== key && older.status === "held") {
							await cancel(older.id, "The issue changed");
						}
					}
					const { runId } = await start(implement, issue, {
						key,
						subject: issue.url,
					});
					ids.push(runId);
				}

				await store
					.entry("dispatcher/passes", s.number())
					.update((passes) => (passes ?? 0) + 1);
				return ids;
			},
		);

		await step.try("heartbeat", { returns: s.boolean() }, async () => {
			const response = await fetch("https://example.com/heartbeat", {
				method: "POST",
				headers: { "content-type": "application/json" },
				body: JSON.stringify({
					host: hash.sha256(os.hostname()),
					platform: os.platform(),
					scheduledAt,
					started,
				}),
				timeout: "10 seconds",
			});
			if (!response.ok) {
				console.warn(response.status, await response.text());
			}
			return response.ok;
		});

		await step("prune logs", { returns: s.null() }, async () => {
			const logs = path.join(os.homedir(), ".cache", "dispatcher");
			if (path.isAbsolute(logs) && (await fs.exists(logs))) {
				for (const name of await fs.list(logs)) {
					const file = path.join(logs, name);
					if (path.basename(path.dirname(file)) === "dispatcher") {
						await fs.remove(file);
					}
				}
			}
			console.debug(`Run ${run.id} (${run.key ?? "no key"}) is done`);
			return null;
		});
	},
);
