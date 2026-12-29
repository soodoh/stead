// What the `stead` types infer and refuse. Only `tsc` reads this file: a type that stops being
// inferred fails `Expect`, and a call that stops being refused leaves its `@ts-expect-error`
// unused.
import {
	agent,
	ask,
	cancel,
	DeletedKeyError,
	type RunSummary,
	runs,
	s,
	start,
	step,
	stop,
	store,
	workflow,
} from "stead";

type Equal<A, B> =
	(<T>() => T extends A ? 1 : 2) extends <T>() => T extends B ? 1 : 2
		? true
		: false;
type Expect<T extends true> = T;

const shape = s.object({
	name: s.string(),
	age: s.optional(s.number()),
	kind: s.literal("a", "b"),
	tags: s.array(s.string()),
	scores: s.record(s.number()),
	parent: s.nullable(s.string()),
	either: s.union(s.boolean(), s.null()),
	extra: s.unknown(),
});

export type InfersAShape = Expect<
	Equal<
		s.Infer<typeof shape>,
		{
			name: string;
			age?: number | undefined;
			kind: "a" | "b";
			tags: string[];
			scores: Record<string, number>;
			parent: string | null;
			either: boolean | null;
			extra: unknown;
		}
	>
>;

// Only an object's property can be left out.
s.optional(s.optional(s.string()));
// @ts-expect-error
s.array(s.optional(s.string()));
// @ts-expect-error
s.record(s.optional(s.string()));
// @ts-expect-error
s.union(s.string(), s.optional(s.number()));
// @ts-expect-error
s.nullable(s.optional(s.string()));
// @ts-expect-error
s.union();
// @ts-expect-error
s.literal({});

const target = workflow(
	"target",
	{ payload: s.object({ issue: s.number() }), returns: s.literal("done") },
	async (payload) => {
		type Payload = Expect<Equal<typeof payload, { issue: number }>>;
		const checked: Payload = true;
		void checked;
		return "done";
	},
);

// A literal that a body or a Step returns stays a literal.
workflow("literal", { returns: s.literal("done") }, async () => "done");
step(
	"literals",
	{ returns: s.object({ to: s.array(s.literal("a")) }) },
	() => ({
		to: ["a"],
	}),
);
step("optional", { returns: s.optional(s.string()) }, async () => undefined);

step(
	"missing property",
	{ returns: s.object({ a: s.string() }) },
	// @ts-expect-error
	async () => ({}),
);

workflow(
	"wrong-return",
	{ returns: s.number() },
	// @ts-expect-error
	async () => "no",
);

// @ts-expect-error
workflow("unknown-option", { version: 1 }, async () => {});

export async function calls(maybe: string | undefined) {
	await start(target, { issue: 1 }, { key: "1" });
	await start(
		target,
		{ issue: 1 },
		{ key: "1", subject: "https://github.com/soodoh/stead/issues/1" },
	);
	await start(target, { issue: 1 }, { key: "2", subject: { threadId: "t1" } });
	// @ts-expect-error
	await start(target, { issue: "1" }, { key: "1" });
	// @ts-expect-error
	await start(target, { issue: 1 }, {});
	const listed = await runs({
		workflow: target,
		status: "held",
		keyPrefix: "1",
		tag: "a",
		subject: { threadId: "t1" },
		limit: 50,
		before: "run-1",
	});
	type Listed = Expect<Equal<typeof listed, RunSummary[]>>;
	await runs({ workflow: "target", status: "skipped" });
	await runs();
	// @ts-expect-error
	await runs({ status: "failed" });
	await cancel("run-1", "superseded");
	// @ts-expect-error
	new DeletedKeyError("msg");
	try {
		await start(target, { issue: 1 }, { key: "deleted" });
	} catch (err) {
		if (err instanceof DeletedKeyError) {
			type DeletedCode = Expect<Equal<typeof err.code, "deleted_key">>;
			type DeletedWorkflow = Expect<Equal<typeof err.workflow, string>>;
			type DeletedKey = Expect<Equal<typeof err.key, string>>;
			const deletedChecks: [DeletedCode, DeletedWorkflow, DeletedKey] = [
				true,
				true,
				true,
			];
			void deletedChecks;
		}
	}

	const value = await step("count", { returns: s.number() }, () => 1);
	type StepValue = Expect<Equal<typeof value, number>>;
	// @ts-expect-error
	await step("wrong", { returns: s.number() }, () => "no");

	const tried = await step.try("try", { returns: s.string() }, async () => "x");
	// @ts-expect-error
	tried.value;

	const text = await agent("text", { brief: "Say hello" });
	type Text = Expect<Equal<typeof text.value, string>>;
	const typed = await agent("typed", {
		brief: "Count",
		returns: s.object({ count: s.number() }),
	});
	type Typed = Expect<Equal<typeof typed.value, { count: number }>>;
	const attempt = await agent.try("attempt", {
		brief: "Count",
		returns: s.number(),
	});
	if (attempt.outcome === "done") {
		type Attempt = Expect<Equal<typeof attempt.value, number>>;
		const checked: Attempt = true;
		void checked;
	}
	await agent("both", {
		brief: "",
		// @ts-expect-error
		workspace: { checkout: true, worktreePath: "/tmp/w" },
	});

	const answer = await ask("merge", {
		title: "Merge?",
		choices: ["yes", { value: "no", requireReason: true }],
	});
	type Choice = Expect<
		Equal<NonNullable<typeof answer>["choice"], "yes" | "no">
	>;

	const entry = store.entry("passes", s.number());
	const passes = await entry.get();
	type Passes = Expect<Equal<typeof passes, number | undefined>>;
	const updated = await entry.update((current) => (current ?? 0) + 1);
	type Updated = Expect<Equal<typeof updated, number>>;
	// @ts-expect-error
	await entry.update(() => "one");
	// @ts-expect-error
	await entry.set("one");
	const prefixed = await store.entries("passes/", s.number());
	type Prefixed = Expect<
		Equal<typeof prefixed, { key: string; value: number }[]>
	>;

	// `stop` never returns, so what follows it is narrowed.
	if (maybe === undefined) {
		stop("nothing to do");
	}
	const narrowed: string = maybe;

	const checks: [
		Listed,
		StepValue,
		Text,
		Typed,
		Choice,
		Passes,
		Updated,
		Prefixed,
	] = [true, true, true, true, true, true, true, true];
	return [checks, narrowed];
}
