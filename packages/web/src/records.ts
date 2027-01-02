/** What the web UI reads of the Environment index records that have no generated type. */
import type {
	ContextUsage,
	EnvironmentIndexCacheSnapshot,
	GitStatusRecord,
	JsonValue,
	Project,
} from "@stead/client";

function fieldsOf(
	index: EnvironmentIndexCacheSnapshot,
	kind: string,
	key: string,
): { readonly [field: string]: JsonValue } | undefined {
	const value = index.records.get(kind)?.get(key);
	return typeof value === "object" && value !== null && !Array.isArray(value)
		? value
		: undefined;
}

function nonBlank(value: unknown): string | undefined {
	return typeof value === "string" && value.trim() !== "" ? value : undefined;
}

/** The parts of a `thread` record that a conversation shows. */
export interface ThreadSummary {
	readonly title: string | undefined;
	readonly projectId: string | undefined;
	/** The seq up to which the Thread has been read, on any Device. */
	readonly readSeq: number;
	/** How full the context window of the Thread's own agent is, not a Subagent's. */
	readonly context: ContextUsage | undefined;
}

export function threadSummary(
	index: EnvironmentIndexCacheSnapshot,
	threadId: string,
): ThreadSummary | undefined {
	const fields = fieldsOf(index, "thread", threadId);
	if (fields === undefined) {
		return undefined;
	}
	return {
		title: nonBlank(fields.title),
		projectId: nonBlank(fields.project_id),
		readSeq: typeof fields.read_seq === "number" ? fields.read_seq : 0,
		context: (fields.context_usage ?? undefined) as ContextUsage | undefined,
	};
}

/** A Project's title, or without one the name of its directory. */
export function projectName(
	index: EnvironmentIndexCacheSnapshot,
	projectId: string,
): string | undefined {
	const project = fieldsOf(index, "project", projectId) as
		| Partial<Project>
		| undefined;
	const path = nonBlank(project?.path)?.replace(/\/+$/, "");
	return nonBlank(project?.title) ?? nonBlank(path?.split("/").pop());
}

/** The git status of a Thread's directory. */
export function gitStatus(
	index: EnvironmentIndexCacheSnapshot,
	threadId: string,
): GitStatusRecord | undefined {
	return fieldsOf(index, "git_status", threadId) as GitStatusRecord | undefined;
}
