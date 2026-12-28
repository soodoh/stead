// Shared by the example Workflows. A subfolder of the workflows folder holds no entry points.
import { s } from "stead";

export const issueSchema = s.object({
	repo: s.string(),
	number: s.number(),
	url: s.string(),
	title: s.string(),
	updatedAt: s.string(),
});
export type Issue = s.Infer<typeof issueSchema>;

/** What a Trigger's Run gets. */
export const tickSchema = s.object({ scheduledAt: s.string() });

export const claimSchema = s.object({
	runId: s.string(),
	worktreePath: s.optional(s.string()),
});

export const implementationSchema = s.union(
	s.object({
		outcome: s.literal("implemented"),
		title: s.string(),
		summary: s.string(),
		notes: s.optional(s.array(s.string())),
	}),
	s.object({ outcome: s.literal("needs_info"), question: s.string() }),
);
export type Implementation = s.Infer<typeof implementationSchema>;

export const reviewSchema = s.object({
	verdict: s.literal("approve", "reject"),
	reason: s.nullable(s.string()),
	scores: s.record(s.number()),
});
