/** What the web UI reads of the Environment index records that have no generated type. */
import type {
	EnvironmentIndexCacheSnapshot,
	GitStatusRecord,
	JsonValue,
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

function text(value: JsonValue | undefined): string | undefined {
	return typeof value === "string" && value.trim() !== "" ? value : undefined;
}

/** The parts of a `thread` record that a conversation shows. */
export interface ThreadSummary {
	readonly title: string | undefined;
	readonly projectId: string | undefined;
	/** The seq up to which the Thread has been read, on any Device. */
	readonly readSeq: number;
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
		title: text(fields.title),
		projectId: text(fields.project_id),
		readSeq: typeof fields.read_seq === "number" ? fields.read_seq : 0,
	};
}

/** A Project's title, or without one the name of its directory. */
export function projectName(
	index: EnvironmentIndexCacheSnapshot,
	projectId: string,
): string | undefined {
	const fields = fieldsOf(index, "project", projectId);
	const path = text(fields?.path)?.replace(/\/+$/, "");
	return text(fields?.title) ?? text(path?.split("/").pop());
}

/** The git status of a Thread's directory. */
export function gitStatus(
	index: EnvironmentIndexCacheSnapshot,
	threadId: string,
): GitStatusRecord | undefined {
	return fieldsOf(index, "git_status", threadId) as GitStatusRecord | undefined;
}
