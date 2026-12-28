// Which Run is working on each issue, in the Store.
import { s, store } from "stead";

const claimSchema = s.object({
	runId: s.string(),
	worktreePath: s.optional(s.string()),
});

export const claimPrefix = (repo: string) => `claim/${repo}#`;

export const claim = (repo: string, number: number) =>
	store.entry(`${claimPrefix(repo)}${number}`, claimSchema);

export const claims = (repo: string) =>
	store.entries(claimPrefix(repo), claimSchema);
