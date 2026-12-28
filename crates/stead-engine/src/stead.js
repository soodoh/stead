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

const ALLOWED_STEP_OPTIONS = new Set(["returns"]);

const ALLOWED_EXEC_OPTIONS = new Set(["cwd", "env", "input"]);

const CONSOLE_METHODS = ["trace", "debug", "log", "info", "warn", "error"];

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

// Runs one Run's code. Steady calls the returned `turns` one at a time, and lets everything that a
// turn sets off come to rest before the next. Whatever happens within a turn was therefore set off
// by the one thing the turn handed over, so `scope`, which each turn sets, says where the running
// code belongs. That holds for calls that run at the same time, too.
//
// While a folder loads there is no Run and no `bridge`, and `scope` stays at "loading".
function createRun(bridge) {
	// - kind: "loading", "body", "step" or "onEnd".
	// - after: outside Steps, the name of the durable call that ended last before this code.
	// - name, open: for a Step, its name and whether it still runs.
	let scope = { kind: "loading" };
	const usedNames = new Set();
	const calls = new Map();
	const hostCalls = new Map();
	// The errors that durable calls threw, with their journaled form. Their stacks are mapped to
	// the workflow's source already, so they must not be mapped again.
	const journaledErrors = new WeakMap();
	let nextHostCall = 0;
	let workflow;

	function durable(kind, name, call) {
		assertNonEmptyString(name, `${kind}() name`);
		if (scope.kind === "loading") {
			throw new Error(`${kind} '${name}' was called outside a Run`);
		}
		if (scope.kind === "step") {
			throw new Error(
				`${kind} '${name}' was called inside Step '${scope.name}'; durable calls don't nest`,
			);
		}
		if (usedNames.has(name)) {
			throw new Error(
				`the name '${name}' is already used in this Run; every durable call needs its own`,
			);
		}
		usedNames.add(name);
		return new Promise((resolve, reject) => {
			calls.set(name, { ...call, scope, resolve, reject });
			bridge.call(name);
		});
	}

	// For every call that reads or changes something outside the Run.
	function callHost(label, request) {
		const allowed =
			scope.kind === "onEnd" || (scope.kind === "step" && scope.open);
		if (!allowed) {
			throw new Error(`${label} can only be called inside a Step or onEnd`);
		}
		return new Promise((resolve, reject) => {
			const id = nextHostCall++;
			hostCalls.set(id, { scope, resolve, reject });
			bridge.callHost(id, toJson(request));
		});
	}

	function step(name, options, fn) {
		assertOptions(options, ALLOWED_STEP_OPTIONS, "step()");
		const { returns } = options;
		if (returns !== undefined && typeof returns?.check !== "function") {
			throw new TypeError("step() option 'returns' must be an s schema");
		}
		if (typeof fn !== "function") {
			throw new TypeError("step() needs a function to run");
		}
		return durable("step", name, { fn, returns });
	}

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
				: bridge.readJournaled(source, scope.after);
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
			return bridge.describeError(value, journaledForm(value));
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
				if (scope.kind === "step" && scope.open) {
					const text = values.map(toText).join(" ").toWellFormed();
					bridge.log(scope.name, method, text);
				}
			};
		}
		globalThis.console = console;
	}

	installConsole();
	// It reads the real clock, and nothing a workflow needs.
	delete globalThis.performance;
	if (bridge !== undefined) {
		installClock();
	}

	// The journaled form of an error that a durable call threw, with what the workflow changed.
	function journaledForm(error) {
		const journaled =
			error instanceof Error ? journaledErrors.get(error) : undefined;
		return (
			journaled &&
			toJson({
				...journaled,
				name: String(error.name),
				message: String(error.message),
			})
		);
	}

	function fromJournal(journaled) {
		const error = new Error(journaled.message);
		Object.defineProperty(error, "name", {
			value: journaled.name ?? "Error",
			configurable: true,
			writable: true,
		});
		error.stack = journaled.stack;
		journaledErrors.set(error, journaled);
		return error;
	}

	const invoke = (fn, ...args) =>
		new Promise((resolve) => resolve(fn?.(...args)));

	function startCode(code, ...args) {
		invoke(code, ...args)
			.then(toJson)
			.then(
				(json) => bridge.codeReturned(json),
				(error) => bridge.codeThrew(error, journaledForm(error)),
			);
	}

	const parse = (json) => (json === undefined ? undefined : JSON.parse(json));

	const turns = {
		startBody(payload, run) {
			scope = { kind: "body" };
			startCode(workflow.body, parse(payload), parse(run));
		},

		startOnEnd(payload, end) {
			scope = { kind: "onEnd", after: scope.after };
			startCode(workflow.options.onEnd, parse(payload), parse(end));
		},

		startStep(name) {
			const { fn, returns } = calls.get(name);
			const own = { kind: "step", name, open: true };
			scope = own;
			invoke(fn)
				.then((value) => {
					const mismatches = returns?.check(value) ?? [];
					if (mismatches.length > 0) {
						const list = mismatches.map((m) => `${m.path}: ${m.message}`);
						throw new TypeError(
							`Step '${name}' returned a value its schema refuses: ${list.join("; ")}`,
						);
					}
					return toJson(value);
				})
				.then(
					(json) => {
						own.open = false;
						bridge.stepReturned(name, json);
					},
					(error) => {
						own.open = false;
						bridge.stepThrew(name, error, journaledForm(error));
					},
				);
		},

		// A result always comes from its journaled form, so a replay sees what the first run saw.
		resolveCall(name, json) {
			const call = calls.get(name);
			scope = { ...call.scope, after: name };
			call.resolve(parse(json));
		},

		rejectCall(name, error) {
			const call = calls.get(name);
			scope = { ...call.scope, after: name };
			call.reject(fromJournal(parse(error)));
		},

		resolveHostCall(id, json) {
			const call = hostCalls.get(id);
			hostCalls.delete(id);
			scope = call.scope;
			call.resolve(parse(json));
		},

		rejectHostCall(id, message) {
			const call = hostCalls.get(id);
			hostCalls.delete(id);
			scope = call.scope;
			call.reject(new Error(message));
		},
	};

	return {
		step,
		exec,
		control: {
			bind(definition) {
				workflow = definition;
			},
			journaledForm,
			turns,
		},
	};
}

export function createSteadRuntime(findMismatches, bridge) {
	const s = createSchemaBuilder(findMismatches);
	const { step, exec, control } = createRun(bridge);
	const workflows = new WeakSet();
	const triggers = new WeakSet();

	function every(interval) {
		assertNonEmptyString(interval, "every() interval");
		const trigger = Object.freeze({ kind: "every", interval });
		triggers.add(trigger);
		return trigger;
	}

	function daily(time, options) {
		assertNonEmptyString(time, "daily() time");
		if (options !== undefined && !isPlainObject(options)) {
			throw new TypeError("daily() options must be an object");
		}
		let weekdays;
		if (options !== undefined) {
			for (const key of Object.keys(options)) {
				if (!ALLOWED_DAILY_OPTIONS.has(key)) {
					throw new TypeError(`unknown daily() option '${key}'`);
				}
			}
			if (options.weekdays !== undefined) {
				if (!Array.isArray(options.weekdays)) {
					throw new TypeError("daily() weekdays must be an array of strings");
				}
				for (const day of options.weekdays) {
					assertNonEmptyString(day, "daily() weekday");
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
				assertNonEmptyString(entry, "workflow option 'resumeAfter' entry");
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
		exports: { workflow, every, daily, s, step, exec },
		isWorkflow,
		control,
	};
}
