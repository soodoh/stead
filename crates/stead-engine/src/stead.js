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

function isPlainObject(value) {
	return typeof value === "object" && value !== null && !Array.isArray(value);
}

function assertNonEmptyString(value, label) {
	if (typeof value !== "string" || value.trim().length === 0) {
		throw new TypeError(`${label} must be a non-empty string`);
	}
}

// `s` only builds JSON Schemas. `findMismatches` is the engine's Rust validator, so a schema
// accepts the same values in a workflow and in Steady.
function createSchemaBuilder(findMismatches) {
	const schemas = new WeakSet();
	const optionals = new WeakSet();
	const anythings = new WeakSet();

	// A string cut through a surrogate pair stringifies to a lone `\udXXX` escape, which the
	// validator's parser refuses, so it becomes the replacement character. Paired surrogates
	// are never escaped.
	function validatorJson(value) {
		return JSON.stringify(value)?.replace(
			/\\(?:(u[dD][89a-fA-F][0-9a-fA-F]{2})|.)/g,
			(match, lone) => (lone ? "\\ufffd" : match),
		);
	}

	function build(toJSONSchema, { optional = false, anything = false } = {}) {
		const schema = Object.freeze({
			toJSONSchema,
			// Checks the value's JSON form, which is what Steady stores.
			check(value) {
				if (value === undefined && (optional || anything)) {
					return [];
				}
				const json = validatorJson(value);
				if (json === undefined) {
					return [{ path: "$", message: "expected a JSON value" }];
				}
				const schemaJson = validatorJson(toJSONSchema());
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

export function createSteadRuntime(findMismatches) {
	const s = createSchemaBuilder(findMismatches);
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
		exports: { workflow, every, daily, s },
		isWorkflow,
	};
}
