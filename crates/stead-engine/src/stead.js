const WORKFLOW_BRAND = Symbol.for("stead.workflow");
const TRIGGER_BRAND = Symbol.for("stead.trigger");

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

export function every(interval) {
	assertNonEmptyString(interval, "every() interval");
	return Object.freeze({
		[TRIGGER_BRAND]: true,
		kind: "every",
		interval,
	});
}

export function daily(time, options) {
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
	const trigger = {
		[TRIGGER_BRAND]: true,
		kind: "daily",
		time,
	};
	if (weekdays !== undefined) {
		trigger.weekdays = weekdays;
	}
	return Object.freeze(trigger);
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

function validateTrigger(trigger) {
	if (!isPlainObject(trigger)) {
		throw new TypeError(
			"workflow trigger must be created with every() or daily()",
		);
	}
	if (trigger.kind === "every") {
		assertNonEmptyString(trigger.interval, "every() interval");
		return Object.freeze({
			[TRIGGER_BRAND]: true,
			kind: "every",
			interval: trigger.interval,
		});
	}
	if (trigger.kind === "daily") {
		assertNonEmptyString(trigger.time, "daily() time");
		if (trigger.weekdays !== undefined) {
			if (!Array.isArray(trigger.weekdays)) {
				throw new TypeError("daily() weekdays must be an array of strings");
			}
			for (const day of trigger.weekdays) {
				assertNonEmptyString(day, "daily() weekday");
			}
			return Object.freeze({
				[TRIGGER_BRAND]: true,
				kind: "daily",
				time: trigger.time,
				weekdays: Object.freeze([...trigger.weekdays]),
			});
		}
		return Object.freeze({
			[TRIGGER_BRAND]: true,
			kind: "daily",
			time: trigger.time,
		});
	}
	throw new TypeError(
		"workflow trigger must be created with every() or daily()",
	);
}

export function workflow(name, optionsOrBody, maybeBody) {
	assertNonEmptyString(name, "workflow name");

	let rawOptions;
	let body;
	if (typeof optionsOrBody === "function" && maybeBody === undefined) {
		rawOptions = {};
		body = optionsOrBody;
	} else {
		rawOptions = optionsOrBody ?? {};
		body = maybeBody;
	}

	if (!isPlainObject(rawOptions)) {
		throw new TypeError("workflow options must be an object");
	}
	if (typeof body !== "function") {
		throw new TypeError("workflow body must be a function");
	}

	for (const key of Object.keys(rawOptions)) {
		if (!ALLOWED_WORKFLOW_OPTIONS.has(key)) {
			throw new TypeError(`unknown workflow option '${key}'`);
		}
	}

	const normalizedOptions = {};

	if (rawOptions.payload !== undefined) {
		validateSchema(rawOptions.payload, "workflow option 'payload'");
		normalizedOptions.payload = rawOptions.payload;
	}

	if (rawOptions.returns !== undefined) {
		validateSchema(rawOptions.returns, "workflow option 'returns'");
		normalizedOptions.returns = rawOptions.returns;
	}

	if (rawOptions.triggers !== undefined) {
		if (!Array.isArray(rawOptions.triggers)) {
			throw new TypeError("workflow option 'triggers' must be an array");
		}
		normalizedOptions.triggers = Object.freeze(
			rawOptions.triggers.map(validateTrigger),
		);
	}

	if (rawOptions.resumeAfter !== undefined) {
		if (!Array.isArray(rawOptions.resumeAfter)) {
			throw new TypeError("workflow option 'resumeAfter' must be an array");
		}
		for (const entry of rawOptions.resumeAfter) {
			assertNonEmptyString(entry, "workflow option 'resumeAfter' entry");
		}
		normalizedOptions.resumeAfter = Object.freeze([...rawOptions.resumeAfter]);
	}

	if (rawOptions.asks !== undefined) {
		if (!isPlainObject(rawOptions.asks)) {
			throw new TypeError("workflow option 'asks' must be an object");
		}
		const asks = {};
		for (const [kind, label] of Object.entries(rawOptions.asks)) {
			assertNonEmptyString(kind, "workflow option 'asks' key");
			assertNonEmptyString(label, `workflow option 'asks.${kind}'`);
			asks[kind] = label;
		}
		normalizedOptions.asks = Object.freeze(asks);
	}

	if (rawOptions.concurrency !== undefined) {
		if (
			typeof rawOptions.concurrency !== "number" ||
			!Number.isInteger(rawOptions.concurrency) ||
			rawOptions.concurrency < 1 ||
			rawOptions.concurrency > 0xffffffff
		) {
			throw new TypeError(
				"workflow option 'concurrency' must be a positive integer",
			);
		}
		normalizedOptions.concurrency = rawOptions.concurrency;
	}

	if (rawOptions.onEnd !== undefined) {
		if (typeof rawOptions.onEnd !== "function") {
			throw new TypeError("workflow option 'onEnd' must be a function");
		}
		normalizedOptions.onEnd = rawOptions.onEnd;
	}

	return Object.freeze({
		[WORKFLOW_BRAND]: true,
		name,
		options: Object.freeze(normalizedOptions),
		body,
	});
}
