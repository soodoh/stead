const ALLOWED_WORKFLOW_OPTIONS = new Set([
	"payload",
	"returns",
	"triggers",
	"resumeAfter",
	"asks",
	"concurrency",
	"onEnd",
]);

const ALLOWED_DAILY_OPTIONS = new Set(["weekdays"]);

const WEEKDAYS = new Set(["mon", "tue", "wed", "thu", "fri", "sat", "sun"]);

const DAILY_TIME = /^(?:[01]\d|2[0-3]):[0-5]\d$/;

const ALLOWED_STEP_OPTIONS = new Set(["returns", "retry"]);

const ALLOWED_RETRY_OPTIONS = new Set(["times", "backoff"]);

const ALLOWED_WITHIN_OPTIONS = new Set(["limit"]);

const ALLOWED_THREAD_REF_KEYS = new Set(["threadId"]);

const ALLOWED_START_OPTIONS = new Set(["key", "subject"]);

const ALLOWED_RUNS_FILTER_OPTIONS = new Set([
	"workflow",
	"status",
	"keyPrefix",
	"tag",
	"subject",
	"limit",
	"before",
]);

const RUN_STATUSES = new Set([
	"running",
	"waiting",
	"paused",
	"held",
	"suspended",
	"completed",
	"stopped",
	"skipped",
	"cancelled",
]);

const ALLOWED_EXEC_OPTIONS = new Set(["cwd", "env", "input"]);

const CONSOLE_METHODS = ["trace", "debug", "log", "info", "warn", "error"];

class DeletedKeyError extends Error {
	constructor(workflow, key, message) {
		super(message);
		this.name = "DeletedKeyError";
		this.code = "deleted_key";
		this.workflow = workflow;
		this.key = key;
	}
}

function isPlainObject(value) {
	return typeof value === "object" && value !== null && !Array.isArray(value);
}

function assertNonEmptyString(value, label) {
	if (typeof value !== "string" || value.trim().length === 0) {
		throw new TypeError(`${label} must be a non-empty string`);
	}
}

function assertOptions(options, allowed, label) {
	if (!isPlainObject(options)) {
		throw new TypeError(`${label} options must be an object`);
	}
	for (const key of Object.keys(options)) {
		if (!allowed.has(key)) {
			throw new TypeError(`unknown ${label} option '${key}'`);
		}
	}
}

// The JSON text of a value, or undefined when it has none, as `undefined` and functions do.
// A string cut through a surrogate pair stringifies to a lone `\udXXX` escape, which the
// engine's parser refuses, so it becomes the replacement character. Paired surrogates are
// never escaped.
function toJson(value) {
	return JSON.stringify(value)?.replace(
		/\\(?:(u[dD][89a-fA-F][0-9a-fA-F]{2})|.)/g,
		(match, lone) => (lone ? "\\ufffd" : match),
	);
}

// `s` only builds JSON Schemas. `findMismatches` is the engine's Rust validator, so a schema
// accepts the same values in a workflow and in Steady.
function createSchemaBuilder(findMismatches) {
	const schemas = new WeakSet();
	const optionals = new WeakSet();
	const anythings = new WeakSet();

	function build(toJSONSchema, { optional = false, anything = false } = {}) {
		const schema = Object.freeze({
			toJSONSchema,
			// Checks the value's JSON form, which is what Steady stores.
			check(value) {
				if (value === undefined && (optional || anything)) {
					return [];
				}
				const json = toJson(value);
				if (json === undefined) {
					return [{ path: "$", message: "expected a JSON value" }];
				}
				const schemaJson = toJson(toJSONSchema());
				return JSON.parse(findMismatches(schemaJson, json));
			},
		});
		schemas.add(schema);
		if (optional) {
			optionals.add(schema);
		}
		if (anything) {
			anythings.add(schema);
		}
		return schema;
	}

	function assertSchema(value, label) {
		if (!schemas.has(value)) {
			throw new TypeError(`${label} must be an s schema`);
		}
	}

	// JSON Schema can only say that an object's property may be left out.
	function assertNotOptional(value, label) {
		assertSchema(value, label);
		if (optionals.has(value)) {
			throw new TypeError(
				`${label} can't be s.optional(); only an s.object() property can be left out`,
			);
		}
	}

	const primitive = (type) => () => build(() => ({ type }));

	function literal(...values) {
		if (values.length === 0) {
			throw new TypeError("s.literal() needs at least one value");
		}
		for (const value of values) {
			const isLiteral =
				value === null ||
				typeof value === "string" ||
				typeof value === "boolean" ||
				Number.isFinite(value);
			if (!isLiteral) {
				throw new TypeError(
					"s.literal() takes strings, finite numbers, booleans and null",
				);
			}
		}
		const distinct = [...new Set(values)];
		return build(() =>
			distinct.length === 1 ? { const: distinct[0] } : { enum: [...distinct] },
		);
	}

	function object(shape) {
		if (!isPlainObject(shape)) {
			throw new TypeError("s.object() takes an object of schemas");
		}
		const fields = Object.entries(shape);
		for (const [name, field] of fields) {
			assertSchema(field, `s.object() property '${name}'`);
		}
		return build(() => ({
			type: "object",
			properties: Object.fromEntries(
				fields.map(([name, field]) => [name, field.toJSONSchema()]),
			),
			required: fields
				.filter(([, field]) => !optionals.has(field))
				.map(([name]) => name),
			additionalProperties: false,
		}));
	}

	function array(item) {
		assertNotOptional(item, "s.array() item");
		return build(() => ({ type: "array", items: item.toJSONSchema() }));
	}

	function record(value) {
		assertNotOptional(value, "s.record() value");
		return build(() => ({
			type: "object",
			additionalProperties: value.toJSONSchema(),
		}));
	}

	function union(...options) {
		if (options.length === 0) {
			throw new TypeError("s.union() needs at least one schema");
		}
		for (const option of options) {
			assertNotOptional(option, "s.union() option");
		}
		return build(
			() => ({ anyOf: options.map((option) => option.toJSONSchema()) }),
			{ anything: options.some((option) => anythings.has(option)) },
		);
	}

	function optional(inner) {
		assertSchema(inner, "s.optional() argument");
		return build(() => inner.toJSONSchema(), { optional: true });
	}

	function nullable(inner) {
		assertNotOptional(inner, "s.nullable() argument");
		return build(() => ({ anyOf: [inner.toJSONSchema(), { type: "null" }] }), {
			anything: anythings.has(inner),
		});
	}

	return Object.freeze({
		string: primitive("string"),
		number: primitive("number"),
		boolean: primitive("boolean"),
		null: primitive("null"),
		unknown: () => build(() => ({}), { anything: true }),
		literal,
		object,
		array,
		record,
		union,
		optional,
		nullable,
	});
}

// `parse` is the engine's, and returns milliseconds, or undefined for text that is no length of time.
function createDurationReader(parse) {
	return (value, label) => {
		const millis = typeof value === "string" ? parse(value) : undefined;
		if (millis === undefined) {
			throw new TypeError(
				`${label} must be a length of time, such as "3 seconds" or "5m"`,
			);
		}
		return millis;
	};
}

const LOADING = { kind: "loading" };
const BODY = { kind: "body" };
const ON_END = { kind: "onEnd" };

// Runs one Run's code. Steady hands it one event at a time, and lets everything that an event sets
// off come to rest before the next.
//
// While a folder loads there is no Run and no `bridge`, and `scope` stays at LOADING.
function createRun(bridge, readDuration, isWorkflow) {
	// What the running code belongs to: LOADING, BODY, ON_END, or an object for one attempt of a Step
	// with its `name`, whether it is still `open`, and whether it was `givenUp` for another attempt.
	// Code can stop at an await or register a callback, and run on after other code did, so both
	// restore the scope they were made in.
	let scope = LOADING;

	// Steady keeps the Step's name with every rejected promise that nothing handles, except for those
	// of an attempt that was given up.
	function enter(next) {
		scope = next;
		bridge?.enter(next.name, next.givenUp === true);
	}

	// The name of the durable call that ended last. Calls end in the same order in a replay.
	let after;
	const usedNames = new Set();
	const calls = new Map();
	const hostCalls = new Map();
	// The errors that durable calls threw, with the call's name and the error's journaled form. Its
	// stack is mapped to the workflow's source already, so it must not be mapped again.
	const callErrors = new WeakMap();
	// Enclosing `within` Pool names through which an error propagated out of `fn`.
	const propagatedPoolCalls = new WeakMap();
	let nextHostCall = 0;
	let workflow;

	function inScope(callback) {
		const own = scope;
		return (...args) => {
			enter(own);
			return callback(...args);
		};
	}

	const passOn = (error) => {
		throw error;
	};

	function installScopes() {
		const { then } = Promise.prototype;
		const define = (target, name, value) =>
			Object.defineProperty(target, name, {
				value,
				configurable: true,
				writable: true,
			});
		define(Promise.prototype, "then", function (onFulfilled, onRejected) {
			return then.call(
				this,
				typeof onFulfilled === "function" ? inScope(onFulfilled) : undefined,
				inScope(typeof onRejected === "function" ? onRejected : passOn),
			);
		});
		const { queueMicrotask } = globalThis;
		define(globalThis, "queueMicrotask", (callback) =>
			queueMicrotask(inScope(callback)),
		);
		// It awaits on its own before it calls back.
		delete Array.fromAsync;

		// QuickJS calls the `then` of an object that isn't a Promise in a job of its own. This only
		// covers an awaited one: one that a promise is resolved with runs in whatever scope is left.
		const settled = (value) =>
			value instanceof Promise || typeof value?.then !== "function"
				? Promise.resolve(value)
				: Promise.resolve().then(
						() => new Promise((resolve, reject) => value.then(resolve, reject)),
					);

		// The engine wraps every `await x` as `__steadResume(await __steadSuspend(x))`.
		define(globalThis, "__steadSuspend", (awaited) => {
			const own = scope;
			return then.call(
				settled(awaited),
				(value) => ({ own, value }),
				(error) => ({ own, error, threw: true }),
			);
		});
		define(globalThis, "__steadResume", ({ own, value, error, threw }) => {
			enter(own);
			if (threw) {
				throw error;
			}
			return value;
		});
	}

	// `call.kind` is the bridge call kind (`step`, `step_try`, `sleep`, `pool`), and `call.options`
	// carries its options to Rust.
	function durable(label, name, call) {
		assertNonEmptyString(name, `${label}() name`);
		if (scope.kind === "loading") {
			throw new Error(`${label} '${name}' was called outside a Run`);
		}
		if (scope.kind === "step") {
			throw new Error(
				`${label} '${name}' was called inside Step '${scope.name}'; durable calls don't nest`,
			);
		}
		if (usedNames.has(name)) {
			throw new Error(
				`the name '${name}' is already used in this Run; every durable call needs its own`,
			);
		}
		usedNames.add(name);
		const pools = scope.pools ?? [];
		return new Promise((resolve, reject) => {
			calls.set(name, { ...call, scope, resolve, reject });
			bridge.call(name, call.kind, toJson(call.options), pools);
		});
	}

	// For every call that reads or changes something outside the Run.
	function callHost(label, request) {
		if (scope.kind !== "onEnd" && !scope.open) {
			throw new Error(`${label} can only be called inside a Step or onEnd`);
		}
		return new Promise((resolve, reject) => {
			const id = nextHostCall++;
			hostCalls.set(id, { scope, resolve, reject });
			bridge.callHost(id, scope.name, toJson(request));
		});
	}

	function readRetry(retry, label) {
		assertOptions(retry, ALLOWED_RETRY_OPTIONS, label);
		const { times, backoff } = retry;
		if (!Number.isInteger(times) || times < 0 || times > 0xffffffff) {
			throw new TypeError(`${label} 'times' must be a whole number`);
		}
		return { times, backoff: readDuration(backoff, `${label} 'backoff'`) };
	}

	function runStep(kind, name, options, fn) {
		assertOptions(options, ALLOWED_STEP_OPTIONS, `${kind}()`);
		const { returns } = options;
		if (returns !== undefined && typeof returns?.check !== "function") {
			throw new TypeError(`${kind}() option 'returns' must be an s schema`);
		}
		const retry =
			options.retry === undefined
				? undefined
				: readRetry(options.retry, `${kind}() retry`);
		if (typeof fn !== "function") {
			throw new TypeError(`${kind}() needs a function to run`);
		}
		const handsBack = kind === "step.try";
		return durable(kind, name, {
			kind: handsBack ? "step_try" : "step",
			fn,
			returns,
			options: retry,
			handsBack,
		});
	}

	const step = (name, options, fn) => runStep("step", name, options, fn);
	step.try = (name, options, fn) => runStep("step.try", name, options, fn);
	Object.freeze(step);

	function sleep(name, duration) {
		assertNonEmptyString(name, "sleep() name");
		const millis = readDuration(duration, "sleep() duration");
		return durable("sleep", name, {
			kind: "sleep",
			options: { duration: millis },
		});
	}

	function within(pool, options, fn) {
		assertNonEmptyString(pool, "within() pool");
		assertOptions(options, ALLOWED_WITHIN_OPTIONS, "within()");
		const { limit } = options;
		if (
			typeof limit !== "number" ||
			!Number.isInteger(limit) ||
			limit < 1 ||
			limit > 0xffffffff
		) {
			throw new TypeError("within() option 'limit' must be a positive integer");
		}
		if (typeof fn !== "function") {
			throw new TypeError("within() needs a function to run");
		}
		return durable("within", pool, {
			kind: "pool",
			fn,
			options: { limit },
		});
	}

	function setMetadata(label, change) {
		if (scope.kind === "loading") {
			throw new Error(`${label} was called outside a Run`);
		}
		if (scope.kind === "step" && !scope.open) {
			throw new Error(
				`${label} can't be called after Step '${scope.name}' has ended`,
			);
		}
		return new Promise((resolve, reject) => {
			const id = nextHostCall++;
			hostCalls.set(id, { scope, resolve, reject });
			const stepName = scope.kind === "step" ? scope.name : undefined;
			const afterCall = scope.kind === "step" ? undefined : after;
			bridge.setMetadata(id, stepName, afterCall, toJson(change));
		});
	}

	function title(text) {
		assertNonEmptyString(text, "title() text");
		return setMetadata("title()", {
			field: "title",
			value: text.toWellFormed(),
		});
	}

	function tags(list) {
		if (!Array.isArray(list)) {
			throw new TypeError("tags() list must be an array of strings");
		}
		const cleaned = [];
		for (const tag of list) {
			assertNonEmptyString(tag, "tags() entry");
			cleaned.push(tag.toWellFormed());
		}
		return setMetadata("tags()", { field: "tags", value: cleaned });
	}

	function parseSubject(target, label) {
		if (typeof target === "string") {
			assertNonEmptyString(target, `${label} target`);
			return target.toWellFormed();
		}
		if (isPlainObject(target)) {
			assertOptions(target, ALLOWED_THREAD_REF_KEYS, `${label} thread`);
			assertNonEmptyString(target.threadId, `${label} threadId`);
			return { threadId: target.threadId.toWellFormed() };
		}
		throw new TypeError(`${label} target must be a URL string or a ThreadRef`);
	}

	function subject(target) {
		const value = parseSubject(target, "subject()");
		return setMetadata("subject()", { field: "subject", value });
	}

	// Steady ends the body once it hears of this, even if the workflow catches the error. The error
	// only keeps the code after the call from running.
	function endBody(call, outcome, reason) {
		assertNonEmptyString(reason, `${call}() reason`);
		if (scope.kind !== "body") {
			throw new Error(`${call}() can only be called in a workflow's body`);
		}
		bridge.endBody(outcome, reason.toWellFormed());
		throw new Error(`${call}(): ${reason}`);
	}

	const stop = (reason) => endBody("stop", "stopped", reason);
	const skip = (reason) => endBody("skip", "skipped", reason);

	async function start(definition, payload, options) {
		if (!isWorkflow(definition)) {
			throw new TypeError("start() needs a workflow definition");
		}
		assertOptions(options, ALLOWED_START_OPTIONS, "start()");
		const { key } = options;
		assertNonEmptyString(key, "start() option 'key'");
		const subjectValue =
			options.subject === undefined
				? undefined
				: parseSubject(options.subject, "start() option 'subject'");
		// Every Run has a payload, and JSON has no `undefined`.
		const request = {
			call: "start",
			workflow: definition.name,
			key: key.toWellFormed(),
			payload: payload ?? null,
		};
		if (subjectValue !== undefined) {
			request.subject = subjectValue;
		}
		return { runId: await callHost("start()", request) };
	}

	async function runs(filter = {}) {
		if (filter === undefined) {
			filter = {};
		}
		assertOptions(filter, ALLOWED_RUNS_FILTER_OPTIONS, "runs()");
		const normalized = {};
		if (filter.workflow !== undefined) {
			if (isWorkflow(filter.workflow)) {
				normalized.workflow = filter.workflow.name;
			} else if (typeof filter.workflow === "string") {
				assertNonEmptyString(filter.workflow, "runs() option 'workflow'");
				normalized.workflow = filter.workflow.toWellFormed();
			} else {
				throw new TypeError(
					"runs() option 'workflow' must be a workflow name or definition",
				);
			}
		}
		if (filter.status !== undefined) {
			if (
				typeof filter.status !== "string" ||
				!RUN_STATUSES.has(filter.status)
			) {
				throw new TypeError(
					`runs() option 'status' must be a valid RunStatus; got ${String(filter.status)}`,
				);
			}
			normalized.status = filter.status;
		}
		if (filter.keyPrefix !== undefined) {
			if (typeof filter.keyPrefix !== "string") {
				throw new TypeError("runs() option 'keyPrefix' must be a string");
			}
			normalized.keyPrefix = filter.keyPrefix.toWellFormed();
		}
		if (filter.tag !== undefined) {
			if (typeof filter.tag !== "string") {
				throw new TypeError("runs() option 'tag' must be a string");
			}
			normalized.tag = filter.tag.toWellFormed();
		}
		if (filter.subject !== undefined) {
			normalized.subject = parseSubject(
				filter.subject,
				"runs() option 'subject'",
			);
		}
		if (filter.limit !== undefined) {
			if (typeof filter.limit !== "number" || !Number.isFinite(filter.limit)) {
				throw new TypeError("runs() option 'limit' must be a finite number");
			}
			normalized.limit = Math.min(500, Math.max(1, Math.trunc(filter.limit)));
		}
		if (filter.before !== undefined) {
			assertNonEmptyString(filter.before, "runs() option 'before'");
			normalized.before = filter.before.toWellFormed();
		}
		return await callHost("runs()", { call: "runs", filter: normalized });
	}

	async function cancel(runId, reason) {
		assertNonEmptyString(runId, "cancel() Run id");
		assertNonEmptyString(reason, "cancel() reason");
		await callHost("cancel()", { call: "cancel", run: runId, reason });
	}

	function assertEntryFits(key, schema, value) {
		const mismatches = schema.check(value);
		if (mismatches.length > 0) {
			throw new TypeError(
				`the Store entry '${key}' doesn't fit its schema: ${listMismatches(mismatches)}`,
			);
		}
	}

	function entry(key, schema) {
		assertNonEmptyString(key, "store.entry() key");
		if (typeof schema?.check !== "function") {
			throw new TypeError("store.entry() needs an s schema");
		}
		const normalizedKey = key.toWellFormed();
		return Object.freeze({
			async get() {
				const request = { call: "read_entry", key: normalizedKey };
				const value = await callHost("store.entry().get()", request);
				if (value !== undefined) {
					assertEntryFits(normalizedKey, schema, value);
				}
				return value;
			},
			async set(value) {
				assertEntryFits(normalizedKey, schema, value);
				if (toJson(value) === undefined) {
					throw new TypeError(
						`the Store entry '${normalizedKey}' can't be undefined; delete() removes it`,
					);
				}
				const request = { call: "set_entry", key: normalizedKey, value };
				await callHost("store.entry().set()", request);
			},
			async delete() {
				const request = { call: "remove_entry", key: normalizedKey };
				await callHost("store.entry().delete()", request);
			},
			async update(fn) {
				if (typeof fn !== "function") {
					throw new TypeError("store.entry().update() needs a function");
				}
				while (true) {
					const snap = await callHost("store.entry().update()", {
						call: "read_entry_versioned",
						key: normalizedKey,
					});
					const current = snap.found ? snap.value : undefined;
					if (current !== undefined) {
						assertEntryFits(normalizedKey, schema, current);
					}
					const next = fn(current);
					if (next instanceof Promise) {
						throw new TypeError(
							"store.entry().update() callback must be synchronous",
						);
					}
					assertEntryFits(normalizedKey, schema, next);
					if (toJson(next) === undefined) {
						throw new TypeError(
							`the Store entry '${normalizedKey}' can't be undefined; delete() removes it`,
						);
					}
					const committed = await callHost("store.entry().update()", {
						call: "update_entry",
						key: normalizedKey,
						value: next,
						expected: snap.expected ?? null,
						localVersion: snap.localVersion,
					});
					if (committed) {
						return next;
					}
				}
			},
		});
	}

	async function entries(prefix, schema) {
		if (typeof prefix !== "string") {
			throw new TypeError("store.entries() prefix must be a string");
		}
		if (typeof schema?.check !== "function") {
			throw new TypeError("store.entries() needs an s schema");
		}
		const list = await callHost("store.entries()", {
			call: "read_entries",
			prefix: prefix.toWellFormed(),
		});
		for (const item of list) {
			assertEntryFits(item.key, schema, item.value);
		}
		return list;
	}

	const store = Object.freeze({ entry, entries });

	function exec(cmd, args = [], options = {}) {
		assertNonEmptyString(cmd, "exec() command");
		if (!Array.isArray(args) || args.some((arg) => typeof arg !== "string")) {
			throw new TypeError("exec() arguments must be an array of strings");
		}
		assertOptions(options, ALLOWED_EXEC_OPTIONS, "exec()");
		return callHost("exec()", { call: "exec", cmd, args, ...options });
	}

	function installClock() {
		const read = (source) =>
			scope.kind === "step"
				? bridge.readLive(source)
				: bridge.readJournaled(source, after);
		const NativeDate = Date;
		NativeDate.now = () => read("now");
		Math.random = () => read("random");
		globalThis.Date = new Proxy(NativeDate, {
			apply: () => new NativeDate(read("now")).toString(),
			construct: (target, args, newTarget) =>
				Reflect.construct(
					target,
					args.length === 0 ? [read("now")] : args,
					newTarget,
				),
		});
		NativeDate.prototype.constructor = globalThis.Date;
	}

	function toText(value) {
		if (value instanceof Error) {
			return bridge.describeError(
				withUsableMessage(value),
				journaledForm(value),
			);
		}
		if (typeof value === "object" && value !== null) {
			try {
				return toJson(value) ?? Object.prototype.toString.call(value);
			} catch {
				return Object.prototype.toString.call(value);
			}
		}
		return String(value);
	}

	// Output outside a Step is dropped, because every replay would write it again.
	function installConsole() {
		const console = {};
		for (const method of CONSOLE_METHODS) {
			console[method] = (...values) => {
				if (scope.open) {
					const text = values.map(toText).join(" ").toWellFormed();
					bridge.log(scope.name, method, text);
				}
			};
		}
		globalThis.console = console;
	}

	installScopes();
	installConsole();
	// It reads the real clock, and nothing a workflow needs.
	delete globalThis.performance;
	if (bridge !== undefined) {
		installClock();
	}

	// Rust can't read a string that was cut through a surrogate pair.
	function withUsableMessage(error) {
		if (typeof error === "string") {
			return error.toWellFormed();
		}
		if (
			error instanceof Error &&
			typeof error.message === "string" &&
			!error.message.isWellFormed()
		) {
			Reflect.set(error, "message", error.message.toWellFormed());
		}
		return error;
	}

	// The journaled form of an error that a durable call threw, with what the workflow changed.
	function journaledForm(error) {
		const known = error instanceof Error ? callErrors.get(error) : undefined;
		return (
			known &&
			toJson({
				...known.journaled,
				name: String(error.name),
				message: String(error.message),
			})
		);
	}

	function markPoolError(error, name) {
		if (!(error instanceof Error)) {
			return;
		}
		let set = propagatedPoolCalls.get(error);
		if (set === undefined) {
			set = new Set();
			propagatedPoolCalls.set(error, set);
		}
		set.add(name);
	}

	// The durable calls whose errors this one is, or was made from with `cause` or `errors`.
	function failedCalls(error) {
		const names = [];
		const seen = new Set();
		const pending = [error];
		while (pending.length > 0) {
			const next = pending.pop();
			if (!(next instanceof Error) || seen.has(next)) {
				continue;
			}
			seen.add(next);
			const known = callErrors.get(next);
			if (known) {
				names.push(known.name);
			}
			const propagated = propagatedPoolCalls.get(next);
			if (propagated) {
				for (const name of propagated) {
					names.push(name);
				}
			}
			pending.push(next.cause);
			if (next instanceof AggregateError) {
				pending.push(...next.errors);
			}
		}
		return names;
	}

	const endWithError = (error) =>
		bridge.codeThrew(
			withUsableMessage(error),
			journaledForm(error),
			failedCalls(error),
		);

	function fromJournal(name, journaled) {
		const error =
			journaled.kind?.code === "deleted_key" &&
			typeof journaled.kind.workflow === "string" &&
			typeof journaled.kind.key === "string"
				? new DeletedKeyError(
						journaled.kind.workflow,
						journaled.kind.key,
						journaled.message,
					)
				: new Error(journaled.message);
		Object.defineProperty(error, "name", {
			value: journaled.name ?? "Error",
			configurable: true,
			writable: true,
		});
		error.stack = journaled.stack;
		callErrors.set(error, { name, journaled });
		return error;
	}

	const invoke = (fn, ...args) =>
		new Promise((resolve) => resolve(fn?.(...args)));

	// The value only counts once Steady has taken it, so an unusable one is an error, too.
	function startCode(code, ...args) {
		invoke(code, ...args)
			.then((value) => bridge.codeReturned(toJson(value)))
			.catch(endWithError);
	}

	const listMismatches = (mismatches) =>
		mismatches.map((m) => `${m.path}: ${m.message}`).join("; ");

	const parse = (json) => (json === undefined ? undefined : JSON.parse(json));

	function endCall(name) {
		const call = calls.get(name);
		if (call.step) {
			call.step.open = false;
		}
		after = name;
		enter(call.scope);
		return call;
	}

	function endHostCall(id) {
		const call = hostCalls.get(id);
		hostCalls.delete(id);
		enter(call.scope);
		return call;
	}

	const events = {
		startBody(payload, run) {
			enter(BODY);
			startCode(workflow.body, parse(payload), parse(run));
		},

		// It runs in a context of its own, so it has to be told the names that the body used.
		startOnEnd(payload, end, namesOfBody) {
			enter(ON_END);
			for (const name of namesOfBody) {
				usedNames.add(name);
			}
			startCode(workflow.options.onEnd, parse(payload), parse(end));
		},

		// Nothing handled this error, although the code itself returned.
		endWithError,

		startStep(name) {
			const call = calls.get(name);
			const { fn, returns } = call;
			// It stays open until Steady ends the attempt, which waits for its host calls.
			call.step = { kind: "step", name, open: true };
			enter(call.step);
			invoke(fn)
				.then((value) => {
					const mismatches = returns?.check(value) ?? [];
					if (mismatches.length > 0) {
						throw new TypeError(
							`Step '${name}' returned a value its schema refuses: ${listMismatches(mismatches)}`,
						);
					}
					bridge.stepReturned(name, toJson(value));
				})
				.catch((error) => events.failStep(name, error));
		},

		failStep(name, error) {
			bridge.stepThrew(
				name,
				withUsableMessage(error),
				journaledForm(error),
				failedCalls(error),
			);
		},

		// The Step's function will run once more. What is left of this attempt's code can't make
		// calls or fail the Step any more.
		giveUpAttempt(name) {
			const call = calls.get(name);
			call.step.open = false;
			call.step.givenUp = true;
			enter(call.scope);
		},

		startPool(name) {
			const call = calls.get(name);
			enter({
				kind: call.scope.kind,
				pools: [...(call.scope.pools ?? []), name],
			});
			invoke(call.fn).then(
				(value) => {
					call.outcome = { ok: true, value };
					bridge.poolReturned(name);
				},
				(error) => {
					const innerCalls = failedCalls(error);
					markPoolError(error, name);
					call.outcome = { ok: false, error };
					bridge.poolThrew(
						name,
						withUsableMessage(error),
						journaledForm(error),
						innerCalls,
					);
				},
			);
		},

		finishPool(name) {
			const call = endCall(name);
			if (call.outcome.ok) {
				call.resolve(call.outcome.value);
			} else {
				call.reject(call.outcome.error);
			}
		},

		// A result always comes from its journaled form, so a replay sees what the first run saw.
		resolveCall(name, json) {
			const call = endCall(name);
			const value = parse(json);
			call.resolve(call.handsBack ? { outcome: "done", value } : value);
		},

		rejectCall(name, json) {
			const call = endCall(name);
			const error = parse(json);
			if (call.handsBack) {
				const reason = error.message || error.name || "it failed";
				call.resolve({ outcome: "failed", reason });
			} else {
				call.reject(fromJournal(name, error));
			}
		},

		resolveHostCall(id, json) {
			endHostCall(id).resolve(parse(json));
		},

		rejectHostCall(id, message, detailJson) {
			const detail = parse(detailJson);
			const error =
				detail?.code === "deleted_key"
					? new DeletedKeyError(detail.workflow, detail.key, message)
					: new Error(message);
			endHostCall(id).reject(error);
		},
	};

	return {
		exports: {
			step,
			sleep,
			within,
			title,
			tags,
			subject,
			exec,
			stop,
			skip,
			start,
			runs,
			cancel,
			store,
		},
		control: {
			bind(definition) {
				workflow = definition;
			},
			events,
		},
	};
}

export function createSteadRuntime(findMismatches, parseDuration, bridge) {
	const s = createSchemaBuilder(findMismatches);
	const readDuration = createDurationReader(parseDuration);
	const workflows = new WeakSet();
	const run = createRun(bridge, readDuration, isWorkflow);
	const triggers = new WeakSet();

	function every(interval) {
		const millis = readDuration(interval, "every() interval");
		if (millis === 0) {
			throw new TypeError("every() interval must be greater than zero");
		}
		const trigger = Object.freeze({ kind: "every", interval });
		triggers.add(trigger);
		return trigger;
	}

	function daily(time, options) {
		if (typeof time !== "string" || !DAILY_TIME.test(time)) {
			throw new TypeError('daily() time must be 24-hour "HH:MM"');
		}
		let weekdays;
		if (options !== undefined) {
			assertOptions(options, ALLOWED_DAILY_OPTIONS, "daily()");
			if (options.weekdays !== undefined) {
				if (!Array.isArray(options.weekdays) || options.weekdays.length === 0) {
					throw new TypeError(
						"daily() weekdays must be a non-empty array of weekday names",
					);
				}
				for (const day of options.weekdays) {
					if (typeof day !== "string" || !WEEKDAYS.has(day)) {
						throw new TypeError(
							`daily() weekday must be one of mon, tue, wed, thu, fri, sat, sun; got ${String(day)}`,
						);
					}
				}
				weekdays = Object.freeze([...options.weekdays]);
			}
		}
		const trigger =
			weekdays !== undefined
				? Object.freeze({ kind: "daily", time, weekdays })
				: Object.freeze({ kind: "daily", time });
		triggers.add(trigger);
		return trigger;
	}

	function validateSchema(value, label) {
		if (!isPlainObject(value)) {
			throw new TypeError(`${label} must be a schema object`);
		}
		if (
			value.toJSONSchema !== undefined &&
			typeof value.toJSONSchema !== "function"
		) {
			throw new TypeError(`${label}.toJSONSchema must be a function`);
		}
	}

	function workflow(name, options, body) {
		assertNonEmptyString(name, "workflow name");
		if (!isPlainObject(options)) {
			throw new TypeError("workflow options must be an object");
		}
		if (typeof body !== "function") {
			throw new TypeError("workflow body must be a function");
		}

		for (const key of Object.keys(options)) {
			if (!ALLOWED_WORKFLOW_OPTIONS.has(key)) {
				throw new TypeError(`unknown workflow option '${key}'`);
			}
		}

		const normalizedOptions = {};

		if (options.payload !== undefined) {
			validateSchema(options.payload, "workflow option 'payload'");
			normalizedOptions.payload = options.payload;
		}

		if (options.returns !== undefined) {
			validateSchema(options.returns, "workflow option 'returns'");
			normalizedOptions.returns = options.returns;
		}

		if (options.triggers !== undefined) {
			if (!Array.isArray(options.triggers)) {
				throw new TypeError("workflow option 'triggers' must be an array");
			}
			for (const trigger of options.triggers) {
				if (!triggers.has(trigger)) {
					throw new TypeError(
						"workflow trigger must be created with every() or daily()",
					);
				}
			}
			normalizedOptions.triggers = Object.freeze([...options.triggers]);
		}

		if (options.resumeAfter !== undefined) {
			if (!Array.isArray(options.resumeAfter)) {
				throw new TypeError("workflow option 'resumeAfter' must be an array");
			}
			for (const entry of options.resumeAfter) {
				readDuration(entry, "workflow option 'resumeAfter' entry");
			}
			normalizedOptions.resumeAfter = Object.freeze([...options.resumeAfter]);
		}

		if (options.asks !== undefined) {
			if (!isPlainObject(options.asks)) {
				throw new TypeError("workflow option 'asks' must be an object");
			}
			const asks = Object.create(null);
			for (const [kind, label] of Object.entries(options.asks)) {
				assertNonEmptyString(kind, "workflow option 'asks' key");
				assertNonEmptyString(label, `workflow option 'asks.${kind}'`);
				asks[kind] = label;
			}
			normalizedOptions.asks = Object.freeze(asks);
		}

		if (options.concurrency !== undefined) {
			if (
				typeof options.concurrency !== "number" ||
				!Number.isInteger(options.concurrency) ||
				options.concurrency < 1 ||
				options.concurrency > 0xffffffff
			) {
				throw new TypeError(
					"workflow option 'concurrency' must be a positive integer",
				);
			}
			normalizedOptions.concurrency = options.concurrency;
		}

		if (options.onEnd !== undefined) {
			if (typeof options.onEnd !== "function") {
				throw new TypeError("workflow option 'onEnd' must be a function");
			}
			normalizedOptions.onEnd = options.onEnd;
		}

		const def = Object.freeze({
			name,
			options: Object.freeze(normalizedOptions),
			body,
		});
		workflows.add(def);
		return def;
	}

	function isWorkflow(value) {
		return isPlainObject(value) && workflows.has(value);
	}

	return {
		exports: { workflow, every, daily, s, DeletedKeyError, ...run.exports },
		isWorkflow,
		control: run.control,
	};
}
