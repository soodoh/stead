// Starts an implement Run for each issue that is ready, and cancels the held Runs that a newer
// edit of an issue has replaced.
import {
	cancel,
	daily,
	env,
	every,
	fetch,
	fs,
	hash,
	os,
	path,
	paths,
	runs,
	s,
	skip,
	start,
	step,
	store,
	workflow,
} from "stead";
import { claims } from "./_lib/claims.ts";
import { output } from "./_lib/commands.ts";
import { type Issue, issueSchema, tickSchema } from "./_lib/schemas.ts";
import implement from "./implement.ts";

/** An issue as `gh` lists it, before the repository is added. */
const rowSchema = s.object({
	number: s.number(),
	url: s.string(),
	title: s.string(),
	updatedAt: s.string(),
});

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
				const listed = await output(
					"gh",
					[
						"issue",
						"list",
						"--label",
						"ready-for-agent",
						"--json",
						"number,url,title,updatedAt",
					],
					{ cwd: os.homedir(), env: { GH_REPO: repo } },
				);
				const rows: s.Infer<typeof rowSchema>[] = JSON.parse(listed);
				const mismatches = s.array(rowSchema).check(rows);
				if (mismatches.length > 0) {
					console.error(mismatches, rowSchema.toJSONSchema());
				}
				return rows.map((row): Issue => ({ ...row, repo }));
			},
		);

		const started = await step(
			"start runs",
			{ returns: s.array(s.string()) },
			async () => {
				const claimed = await claims(repo);
				console.info(`${claimed.length} issues are claimed`);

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

		await step.try("heartbeat", { returns: s.unknown() }, async () => {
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
			return response.json();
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
			const folder = path.join(paths.state, "dispatcher");
			await fs.mkdir(folder);
			await fs.writeText(path.join(folder, "last-pass"), scheduledAt);
			console.debug(`Run ${run.id} (${run.key ?? "no key"}) is done`);
			return null;
		});
	},
);
