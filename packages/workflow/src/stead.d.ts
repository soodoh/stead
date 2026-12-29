// The types of the `stead` module that Workflows import.
//
// Steady ships this file beside its `tsc`, type-checks Workflows against it, and writes a copy to
// `.stead/stead.d.ts` in the workflows folder for editors. It is written by hand, so a change to
// the module changes this file too.
//
// Workflows run in Steady's own engine: there are no Node built-ins, no npm packages and no web
// globals. `console`, declared at the end of this file, is the one global beyond the language.
//
// The engine has to know which Step code belongs to after each `await`, so it refuses to load a
// Workflow with an await it can't see: `for await`, an async generator or `await using`. There is no
// `Array.fromAsync` either. Await each value in a plain loop.
//
// A version of a Workflow is its file and every file that one imports, so an `import()` has to name
// its file with a string literal.

declare module "stead" {
	/**
	 * A length of time, such as `"3 seconds"`, `"5m"` or `"45 minutes"`: a whole number of `ms`,
	 * `s`, `m`, `h` or `d`, or of the unit's name in full.
	 */
	export type Duration = string;

	// Schemas

	const output: unique symbol;
	const optionality: unique symbol;

	/** A JSON Schema, as `toJSONSchema()` returns it. */
	export interface JSONSchema {
		readonly [keyword: string]: unknown;
	}

	/** One way a value doesn't fit a schema. */
	export interface Mismatch {
		/** JSON path of the value at fault, such as `$` or `$.items[0].id`. */
		path: string;
		message: string;
	}

	/** A type and its runtime check in one definition, built with {@link s}. */
	export interface Schema<T> {
		readonly [output]?: () => T;
		/** The JSON Schema that describes the same values. */
		toJSONSchema(): JSONSchema;
		/** Every way `value`'s JSON form doesn't fit. An empty list means it fits. */
		check(value: unknown): Mismatch[];
	}

	/** An object property that may be left out, made by `s.optional()`. */
	export interface OptionalSchema<T> extends Schema<T> {
		readonly [optionality]: true;
	}

	/** Any schema but an optional one: only an object's property can be left out. */
	export type RequiredSchema<T = unknown> = Schema<T> & {
		readonly [optionality]?: never;
	};

	/** A value that `s.literal()` takes. */
	export type Literal = string | number | boolean | null;

	/** The properties of an `s.object()`. */
	export interface Shape {
		readonly [property: string]: Schema<unknown>;
	}

	type Flatten<T> = { [K in keyof T]: T[K] } & {};

	type ObjectOutput<S extends Shape> = Flatten<
		{
			[K in keyof S as S[K] extends OptionalSchema<unknown>
				? never
				: K]: s.Infer<S[K]>;
		} & {
			[K in keyof S as S[K] extends OptionalSchema<unknown>
				? K
				: never]?: s.Infer<S[K]>;
		}
	>;

	export interface SchemaBuilder {
		string(): Schema<string>;
		number(): Schema<number>;
		boolean(): Schema<boolean>;
		null(): Schema<null>;
		/** Any JSON value, or nothing. */
		unknown(): Schema<unknown>;
		/** Exactly one of `values`. */
		literal<const V extends [Literal, ...Literal[]]>(
			...values: V
		): Schema<V[number]>;
		/** An object with these properties and no others. */
		object<S extends Shape>(shape: S): Schema<ObjectOutput<S>>;
		array<T>(item: RequiredSchema<T>): Schema<T[]>;
		/** An object with any property names, each holding a `value`. */
		record<T>(value: RequiredSchema<T>): Schema<Record<string, T>>;
		/** A value that fits any one of `options`. */
		union<const O extends [RequiredSchema, ...RequiredSchema[]]>(
			...options: O
		): Schema<s.Infer<O[number]>>;
		/** Lets an object's property be left out. */
		optional<T>(inner: Schema<T>): OptionalSchema<T | undefined>;
		nullable<T>(inner: RequiredSchema<T>): Schema<T | null>;
	}

	/** Builds schemas for payloads, Step results, agent output and Store entries. */
	export const s: SchemaBuilder;

	export namespace s {
		/** The type of the values that fit a schema: `s.Infer<typeof schema>`. */
		type Infer<S extends Schema<unknown>> =
			S extends Schema<infer T> ? T : never;
	}

	// Constraining a type parameter to this keeps `"done"` returned by a function from widening to
	// `string`, and leaves arrays mutable.
	type Returnable =
		// biome-ignore lint/complexity/noBannedTypes: `{}` is any value but `null` and `undefined`.
		{} | null | undefined | Returnable[] | { [property: string]: Returnable };

	// Workflows and Triggers

	const trigger: unique symbol;

	/** A rule that starts a Run on its own, made by {@link every} or {@link daily}. */
	export interface Trigger {
		readonly [trigger]: true;
	}

	export type Weekday = "mon" | "tue" | "wed" | "thu" | "fri" | "sat" | "sun";

	/**
	 * Starts a Run at each `interval`. The Run's payload is `{ scheduledAt }`, and its key is
	 * `<workflow>/<due time>`.
	 */
	export function every(interval: Duration): Trigger;

	/**
	 * Starts a Run once a day at `time`, as `"HH:MM"` in the Environment's local time. The Run's
	 * payload and key are as for {@link every}.
	 */
	export function daily(
		time: string,
		options?: { weekdays?: readonly Weekday[] },
	): Trigger;

	/** The Run that a Workflow's body is running as. */
	export interface RunContext {
		readonly id: string;
		readonly key: string | undefined;
	}

	/** How a finished Run ended. */
	export interface RunEnd {
		readonly id: string;
		readonly outcome: "completed" | "stopped" | "skipped" | "cancelled";
		readonly reason?: string;
	}

	export interface WorkflowOptions<Payload, Returns> {
		/** What a Run is started with. */
		payload?: Schema<Payload>;
		/** What the body returns. */
		returns?: Schema<Returns>;
		triggers?: readonly Trigger[];
		/**
		 * How long to wait before each retry of a paused Run. After the last one, or at once when
		 * the list is empty, the Run is held in Needs you. Left out, the `workflows.resume_after`
		 * setting applies.
		 */
		resumeAfter?: readonly Duration[];
		/** The kinds of {@link ask} this Workflow makes, each with the label Needs you shows. */
		asks?: Readonly<Record<string, string>>;
		/** How many Runs of this Workflow may run at once. The others wait their turn, in order. */
		concurrency?: number;
		/**
		 * Runs after the body finishes, whatever the outcome. It is part of the Run: it may run
		 * Steps, whose names have to differ from the body's, and an error in it pauses the Run. The
		 * body never runs again after that.
		 *
		 * It doesn't see what the body left in variables. A cancelled Run may have stopped anywhere,
		 * even before its first Step or in the middle of one.
		 */
		onEnd?: (payload: NoInfer<Payload>, end: RunEnd) => void | Promise<void>;
	}

	const payloadType: unique symbol;
	const returnsType: unique symbol;

	/** A Workflow, as {@link workflow} defines it. */
	export interface Workflow<Payload = unknown, Returns = unknown> {
		readonly [payloadType]?: Payload;
		readonly [returnsType]?: Returns;
		readonly name: string;
	}

	/**
	 * Defines a Workflow. An entry point's `export default` is one, or an array of them.
	 *
	 * A Run replays `body` from the top after Steady restarts, so everything with an effect belongs
	 * in a {@link step}. Each Step, agent step, ask, sleep, Pool and pull request wait has a name
	 * that is unique within the Run. Outside Steps, `Date.now()` and `Math.random()` return the
	 * same values on replay.
	 */
	export function workflow<
		Payload = unknown,
		const Returns extends Returnable = unknown,
	>(
		name: string,
		options: WorkflowOptions<Payload, Returns>,
		body: (
			payload: NoInfer<Payload>,
			run: RunContext,
		) => NoInfer<Returns> | Promise<NoInfer<Returns>>,
	): Workflow<Payload, Returns>;

	// Steps

	export interface StepOptions<T> {
		/** What the Step returns. */
		returns: Schema<T>;
		/**
		 * Retries a failed Step up to `times` more times, doubling the wait from `backoff`. The Step
		 * throws once those are used up, and has all of them again if a resumed Run retries it.
		 */
		retry?: { times: number; backoff: Duration };
	}

	export type StepOutcome<T> =
		{ outcome: "done"; value: T } | { outcome: "failed"; reason: string };

	export interface Step {
		/**
		 * Runs `fn` and records its result, and a replay then returns that instead of running `fn`
		 * again. `fn` may run again after a failure, or a crash before the result was recorded.
		 *
		 * The Step ends once `fn` and every host call it made have ended, awaited or not. An error
		 * that its code leaves unhandled fails it. If its code fails after the Step has ended, the
		 * Run pauses and the Step runs again.
		 *
		 * What it changes in the Store, and the Runs it starts and cancels, commit together with its
		 * result. If `fn` fails, none of that happens.
		 *
		 * Steps can't hold other durable calls.
		 */
		<const T extends Returnable>(
			name: string,
			options: StepOptions<T>,
			fn: () => NoInfer<T> | Promise<NoInfer<T>>,
		): Promise<T>;
		/**
		 * As `step`, but hands back a failure instead of throwing it, once the retries are used up.
		 * The failure is recorded like any result, so resuming the Run doesn't try the Step again.
		 */
		try<const T extends Returnable>(
			name: string,
			options: StepOptions<T>,
			fn: () => NoInfer<T> | Promise<NoInfer<T>>,
		): Promise<StepOutcome<T>>;
	}

	export const step: Step;

	// Durable waits

	/** Waits for `duration` on a durable timer. A Pool place held around it stays held. */
	export function sleep(name: string, duration: Duration): Promise<void>;

	/**
	 * Waits for a place in the Pool named `pool`, runs `fn`, then gives the place back. At most
	 * `limit` Runs hold a place at once, and waiting Runs get one in the order they arrived. `fn`
	 * may hold Steps and other durable calls.
	 */
	export function within<T>(
		pool: string,
		options: { limit: number },
		fn: () => T | Promise<T>,
	): Promise<T>;

	// Run metadata

	/** A Thread, as agent steps return it. It is plain data, so a payload or the Store can hold it. */
	export interface ThreadRef {
		readonly threadId: string;
	}

	/** What a Run is about: an issue or pull request URL, or a Thread. */
	export type Subject = string | ThreadRef;

	/** Sets the Run's title. */
	export function title(text: string): Promise<void>;
	/** Sets the Run's tags. */
	export function tags(list: readonly string[]): Promise<void>;
	/** Sets what the Run is about. */
	export function subject(target: Subject): Promise<void>;

	/**
	 * Ends the Run as `stopped`: a give-up that the Workflow handled. Catching what it throws
	 * doesn't keep the Run going. It works only in the body, outside Steps.
	 */
	export function stop(reason: string): never;
	/** Ends the Run as `skipped`: there was nothing to do. It works as {@link stop} does. */
	export function skip(reason: string): never;

	// Other Runs, inside Steps and `onEnd`

	export type RunStatus =
		| "running"
		| "waiting"
		| "paused"
		| "held"
		| "suspended"
		| "completed"
		| "stopped"
		| "skipped"
		| "cancelled";

	export interface RunSummary {
		id: string;
		workflow: string;
		key?: string;
		title?: string;
		status: RunStatus;
		/** The reason or error behind the status. */
		detail?: string;
		tags: string[];
		subject?: Subject;
		startedAt: string;
		endedAt?: string;
	}

	export interface RunsFilter {
		workflow?: string | Workflow;
		status?: RunStatus;
		/** A literal prefix of the key, not a pattern. */
		keyPrefix?: string;
		tag?: string;
		subject?: Subject;
		/** From 1 to 500, which is the default. */
		limit?: number;
		/** A Run id, for the page after it. */
		before?: string;
	}

	/**
	 * Thrown by {@link start} when a Run of `workflow` with `key` was deleted, so the key can't be
	 * used to start the work again.
	 */
	export class DeletedKeyError extends Error {
		readonly code: "deleted_key";
		readonly workflow: string;
		readonly key: string;
		private constructor();
	}

	/**
	 * Starts a Run of `definition`. A key names one Run of a Workflow across all its versions: when
	 * a Run already holds `key`, finished or not, this returns its id, starts nothing, and ignores
	 * `payload` and `subject`. Throws {@link DeletedKeyError} when a Run that held `key` has been
	 * deleted.
	 */
	export function start<Payload>(
		definition: Workflow<Payload, unknown>,
		payload: NoInfer<Payload>,
		options: { key: string; subject?: Subject },
	): Promise<{ runId: string }>;

	/** Run summaries, newest first. */
	export function runs(filter?: RunsFilter): Promise<RunSummary[]>;

	/**
	 * Cancels another Run, stopping its agents. Its `onEnd` still runs. A Run that is over, or whose
	 * `onEnd` is at work, is left alone. One that is paused or held because its `onEnd` failed ends
	 * without another try.
	 */
	export function cancel(runId: string, reason: string): Promise<void>;

	// The Store, inside Steps and `onEnd`

	export interface StoreEntry<T> {
		get(): Promise<T | undefined>;
		set(value: T): Promise<void>;
		delete(): Promise<void>;
		/** Sets the value that `fn` makes from the current one, and returns it. */
		update(fn: (current: T | undefined) => T): Promise<T>;
	}

	/**
	 * Steady's durable key-value memory, shared by every Workflow. Values are checked against the
	 * schema as they are read and written.
	 */
	export const store: {
		entry<T>(key: string, schema: Schema<T>): StoreEntry<T>;
		/** The entries whose keys start with `prefix`. */
		entries<T>(
			prefix: string,
			schema: Schema<T>,
		): Promise<{ key: string; value: T }[]>;
	};

	// Agent steps

	/** How to make a new Worktree. */
	export interface WorktreeOptions {
		/** The ref it starts from. */
		base?: string;
		/** The branch it checks out. */
		branch?: string;
		/** Whether to fetch the base first. */
		fetch?: boolean;
	}

	export interface AgentOptions {
		/** The first message. */
		brief: string;
		/** A Harness profile's slug. Left out, the profile new Threads get. */
		profile?: string;
		model?: string;
		effort?: string;
		/** Model options, such as `{ fast: true }`. */
		options?: Readonly<Record<string, string | boolean>>;
		access?: "supervised" | "auto_accept_edits" | "auto" | "full";
		/** Plan mode. */
		plan?: boolean;
		/** A Project, as `"owner/repo"` or its repository's path. */
		project?: string;
		/** Where the agent works: the Project's checkout, a new Worktree or an existing one. */
		workspace?:
			| { checkout: true; worktree?: never; worktreePath?: never }
			| {
					worktree: WorktreeOptions;
					checkout?: never;
					worktreePath?: never;
			  }
			| { worktreePath: string; checkout?: never; worktree?: never };
		/** Continue this Thread instead of starting one. */
		thread?: ThreadRef;
		/** The Thread's title. Left out, `<workflow>: <step name>`. */
		title?: string;
		/** Issue and pull request URLs to link to the Thread. */
		links?: readonly string[];
		/** 45 minutes by default. Time spent waiting on the user doesn't count. */
		timeout?: Duration;
		/**
		 * For a Harness that doesn't report its Background work: how long to wait for another Turn
		 * before asking again for the output.
		 */
		quiet?: Duration;
		/** Whether to archive the Thread when the step ends. True by default. */
		archive?: boolean;
	}

	export interface AgentResult<A> {
		value: A;
		thread: ThreadRef;
	}

	export type AgentFailureKind =
		"usage_limit" | "timeout" | "setup_failed" | "no_output" | "error";

	export type AgentOutcome<A> =
		| { outcome: "done"; value: A; thread: ThreadRef }
		| {
				outcome: "failed";
				kind: AgentFailureKind;
				reason: string;
				/** When a usage limit resets. */
				resetAt?: string;
				thread?: ThreadRef;
		  };

	export interface Agent {
		/**
		 * Starts a Thread on `brief`, or sends `brief` to `thread`, once. Waits for the agent to
		 * submit a value that fits `returns`.
		 */
		<A>(
			name: string,
			options: AgentOptions & { returns: Schema<A> },
		): Promise<AgentResult<A>>;
		/** Without `returns`, the value is the last message the agent wrote. */
		(
			name: string,
			options: AgentOptions & { returns?: never },
		): Promise<AgentResult<string>>;
		/** As `agent`, but hands back a failure instead of throwing it. */
		try<A>(
			name: string,
			options: AgentOptions & { returns: Schema<A> },
		): Promise<AgentOutcome<A>>;
		try(
			name: string,
			options: AgentOptions & { returns?: never },
		): Promise<AgentOutcome<string>>;
	}

	export const agent: Agent;

	// Asks

	export interface AskChoice<C extends string> {
		value: C;
		description?: string;
		/** The answer must give a reason. */
		requireReason?: boolean;
	}

	export interface AskOptions<C extends string> {
		title: string;
		choices: readonly (C | AskChoice<C>)[];
		/** A key of the Workflow's `asks`. */
		kind?: string;
		links?: readonly { label: string; url: string }[];
		/** JSON shown with the ask. */
		data?: unknown;
		timeout?: Duration;
	}

	export interface AskAnswer<C extends string> {
		choice: C;
		reason?: string;
		answeredAt: string;
		/** The Device that answered. */
		answeredBy: string;
	}

	/**
	 * Asks the user through Needs you and waits for the answer. Returns `undefined` once `timeout`
	 * passes.
	 */
	export function ask<const C extends string>(
		name: string,
		options: AskOptions<C>,
	): Promise<AskAnswer<C> | undefined>;

	// Pull requests on GitHub

	/** A pull request's URL, or its repository as `owner/name` with its number. */
	export type PullRequestRef = string | { repo: string; number: number };

	export interface PullRequestStanding {
		state: "open" | "closed" | "merged";
		checks: "passing" | "failing" | "pending" | "none";
		mergeability: "mergeable" | "conflicting" | "unknown";
		headSha: string;
		url: string;
	}

	export const pr: {
		/**
		 * Waits until no check is pending (or the pull request is no longer open), or until it is
		 * merged or closed. Returns `undefined` once `timeout` passes.
		 */
		wait(
			name: string,
			pullRequest: PullRequestRef,
			options: { until: "checks" | "merged" | "closed"; timeout?: Duration },
		): Promise<PullRequestStanding | undefined>;
		/** Inside a Step or `onEnd`. */
		comment(pullRequest: PullRequestRef, body: string): Promise<void>;
		/**
		 * Squash-merges, inside a Step. Throws with GitHub's message when the head is no longer
		 * `head`.
		 */
		merge(
			pullRequest: PullRequestRef,
			options: { method: "squash"; head: string },
		): Promise<void>;
	};

	// Host functions. `exec`, `fs` and `fetch` work only inside a Step or `onEnd`.

	export interface ExecResult {
		/** `null` when a signal ended the program. */
		code: number | null;
		stdout: string;
		stderr: string;
		signal: string | null;
	}

	/**
	 * Runs a program with Steady's environment plus `env`. A non-zero exit doesn't throw: it
	 * throws only when the program can't start or times out.
	 */
	export function exec(
		cmd: string,
		args: readonly string[],
		options?: {
			cwd?: string;
			env?: Readonly<Record<string, string>>;
			input?: string;
			timeout?: Duration;
		},
	): Promise<ExecResult>;

	/** The file system of the machine Steady runs on. */
	export const fs: {
		readText(path: string): Promise<string>;
		writeText(path: string, text: string): Promise<void>;
		exists(path: string): Promise<boolean>;
		/** The names in a folder. */
		list(path: string): Promise<string[]>;
		stat(path: string): Promise<{
			isFile: boolean;
			isDirectory: boolean;
			size: number;
			modifiedAt: string;
		}>;
		/** Makes a folder and any missing parents. One that exists is left as it is. */
		mkdir(path: string): Promise<void>;
		remove(path: string): Promise<void>;
	};

	export interface FetchResponse {
		status: number;
		ok: boolean;
		headers: Record<string, string>;
		text(): Promise<string>;
		json(): Promise<unknown>;
	}

	/** Makes an HTTP request. */
	export function fetch(
		url: string,
		options?: {
			method?: string;
			headers?: Readonly<Record<string, string>>;
			body?: string;
			timeout?: Duration;
		},
	): Promise<FetchResponse>;

	/** Works on path strings, without touching the file system. */
	export const path: {
		join(...parts: string[]): string;
		resolve(...parts: string[]): string;
		dirname(path: string): string;
		basename(path: string): string;
		relative(from: string, to: string): string;
		isAbsolute(path: string): boolean;
	};

	/** The machine Steady runs on. */
	export const os: {
		homedir(): string;
		hostname(): string;
		platform(): string;
	};

	export const hash: {
		/** The hex SHA-256 of `text`. */
		sha256(text: string): string;
	};

	/** Steady's environment. */
	export const env: Readonly<Record<string, string | undefined>>;

	export const paths: {
		/** The folder for Workflows' own files. */
		readonly state: string;
	};

	// Steady's Projects, Worktrees, Threads and quota, inside Steps and `onEnd`

	export const projects: {
		/** The repository path of the Project named `"owner/repo"` or at a path. Throws if none. */
		resolve(project: string): Promise<string>;
	};

	export const worktrees: {
		/** Makes a Worktree and runs the Project's setup command. Throws if that fails. */
		create(
			options: WorktreeOptions & { project: string },
		): Promise<{ path: string; branch: string }>;
		/** Removes a Worktree that this Run made. */
		remove(path: string): Promise<void>;
	};

	export const threads: {
		/** Links an issue or pull request to a Thread. */
		link(thread: ThreadRef, url: string): Promise<void>;
	};

	/** What one billing account has used of each of its quota windows. */
	export interface QuotaRecord {
		account: string;
		windows: {
			name: string;
			used: number;
			limit: number;
			resetsAt?: string;
		}[];
		/** Where the numbers come from. */
		source: string;
		/** When they were last read, which says how stale they are. */
		updatedAt: string;
		/** The Harness profiles that bill to this account. */
		profiles: string[];
	}

	/** Steady's quota records, one for each billing account. */
	export function quota(): Promise<QuotaRecord[]>;
}

/**
 * Captured for each Step into the Run's log, up to 64 KiB for one Step. Output outside a Step is
 * dropped, because every replay would write it again.
 */
interface Console {
	debug(...data: unknown[]): void;
	error(...data: unknown[]): void;
	info(...data: unknown[]): void;
	log(...data: unknown[]): void;
	trace(...data: unknown[]): void;
	warn(...data: unknown[]): void;
}

declare var console: Console;
