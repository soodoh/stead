/**
 * The Stead pi extension. The pi adapter embeds this file, and Steady writes it to its state
 * directory and loads it into every pi it launches with `--extension`. It is never installed
 * into pi's own config.
 *
 * pi's RPC wire doesn't name its version or the entries it adds to a session, and has no way to
 * rewind. So in RPC mode this reports the first two and provides the third. pi has no tool to ask
 * the user with either, so in RPC mode the agent also gets one from here.
 *
 * `src/pi/wire.rs` reads what this writes in RPC mode, so change them together.
 */
import {
	type ExtensionAPI,
	type ExtensionCommandContext,
	type ExtensionContext,
	type SessionEntry,
	type SessionManager,
	type ToolDefinition,
	VERSION,
} from "@earendil-works/pi-coding-agent";

/** What one RPC status line says. */
type Report =
	| { type: "session"; id: string; version: string }
	| { type: "entry"; id: string; role: string; timestamp: number };

/** The status key and custom entry type that are Stead's. */
const KEY = "stead";

/** The tool that asks the user. Another extension can have one of the same name. */
const QUESTION_TOOL_NAME = "ask_user_question";
/** The title of the dialog that holds all the questions of a call. */
const QUESTIONS_DIALOG = "stead:questions";

/** What the model calls the question tool with, as it does Claude's `AskUserQuestion`. */
interface AskInput {
	questions: {
		question: string;
		header: string;
		multiSelect?: boolean;
		options: { label: string; description: string; preview?: string }[];
	}[];
}

/** What Stead answers the dialog with. A cancelled one means that the Turn is stopped. */
type Reply = { type: "answered"; answers: Answer[] } | { type: "dismissed" };

interface Answer {
	question_id: string;
	selected?: string[];
	text?: string;
}

export default function stead(pi: ExtensionAPI): void {
	/** The entries that were reported or were there before. */
	const known = new Set<string>();

	pi.on("session_start", (_event, ctx) => {
		for (const entry of ctx.sessionManager.getEntries()) {
			known.add(entry.id);
		}
		if (ctx.mode === "rpc") {
			const id = ctx.sessionManager.getSessionId();
			report(ctx, { type: "session", id, version: VERSION });
			// Of the tools with one name, pi takes the one whose extension comes first, and Stead
			// launches pi with this one before any other. It is registered only now, because pi says
			// only now which mode it is in, and refuses to start if two extensions register the same
			// name while they load.
			pi.registerTool(QUESTION_TOOL);
			activateQuestionTool(pi);
		}
	});

	// A Rewind, among others.
	pi.on("session_tree", (_event, ctx) => {
		if (ctx.mode === "rpc") {
			activateQuestionTool(pi);
		}
	});

	// pi tells extensions about a message before it adds the message to the session, so its entry
	// is there by the next of these. pi emits each of them on the wire only after this has run,
	// except `context`, which it doesn't emit at all.
	for (const event of [
		"message_start",
		"context",
		"tool_execution_start",
		"turn_end",
		"agent_end",
		"agent_settled",
	]) {
		pi.on(event, (_event, ctx) => {
			if (ctx.mode === "rpc") {
				reportEntries(ctx, known);
			}
		});
	}

	pi.registerCommand("stead-rewind", {
		description: "Rewind to an entry of this session (used by Stead)",
		handler: async (args, ctx) => {
			await ctx.waitForIdle();
			await rewind(ctx, args.trim());
		},
	});
}

function report(ctx: ExtensionContext, line: Report): void {
	ctx.ui.setStatus(KEY, JSON.stringify(line));
}

/** Reports the messages that were added to the current branch since the last time. */
function reportEntries(ctx: ExtensionContext, known: Set<string>): void {
	const added: SessionEntry[] = [];
	let id = ctx.sessionManager.getLeafId();
	while (id !== null && !known.has(id)) {
		known.add(id);
		const entry = ctx.sessionManager.getEntry(id);
		if (!entry) {
			break;
		}
		added.push(entry);
		id = entry.parentId;
	}
	for (const { id, message } of added.reverse()) {
		if (message) {
			const { role, timestamp } = message;
			report(ctx, { type: "entry", id, role, timestamp });
		}
	}
}

/**
 * Makes `target` the last entry of the conversation. What came after it stays in the session, on
 * a branch of its own.
 *
 * pi can navigate to an entry, but then goes to the one before if it is a user message, and
 * forgets where it was when the process ends. So this puts a marker after the target, which
 * pi resumes from, and navigates to that.
 */
async function rewind(
	ctx: ExtensionCommandContext,
	target: string,
): Promise<void> {
	// pi's types leave out the methods that change a session, but it is the same object.
	const session = ctx.sessionManager as SessionManager;
	const leaf = session.getLeafId();
	const last = lastToKeep(session, target);
	session.branch(last);
	const marker = session.appendCustomEntry(KEY, { rewoundTo: last });
	if (leaf === null) {
		session.resetLeaf();
	} else {
		session.branch(leaf);
	}
	try {
		const { cancelled } = await ctx.navigateTree(marker, { summarize: false });
		if (cancelled) {
			throw new Error("another extension cancelled it");
		}
	} catch (error) {
		// The marker is the last entry in the file, so pi would resume from it.
		session.appendCustomEntry(KEY, { rewindFailed: last });
		throw error;
	}
}

/**
 * The target, or the last of the tool results after it. A model refuses a conversation in which
 * a tool call has no result.
 */
function lastToKeep(session: SessionManager, target: string): string {
	if (!session.getEntry(target)) {
		throw new Error(`this session has no entry ${target}`);
	}
	let last = target;
	let at = target;
	for (const { id, parentId, message } of session.getEntries()) {
		if (parentId !== at) {
			continue;
		}
		if (message && message.role !== "toolResult") {
			break;
		}
		// An extension can add entries of its own between the results.
		at = id;
		if (message) {
			last = id;
		}
	}
	return last;
}

/**
 * Turns the question tool on. pi goes by what the session says, which can be that the name was
 * off: pi's own TUI may have had no such tool, or another extension may have turned its own off.
 */
function activateQuestionTool(pi: ExtensionAPI): void {
	const active = pi.getActiveTools();
	if (!active.includes(QUESTION_TOOL_NAME)) {
		pi.setActiveTools([...active, QUESTION_TOOL_NAME]);
	}
}

const QUESTION_TOOL: ToolDefinition<AskInput> = {
	name: QUESTION_TOOL_NAME,
	label: "Ask the user",
	description: `Ask the user one or more questions and wait for the answers. Use it when you need a decision that is the user's to make and that you can't settle from the request, the code or a sensible default.

- Ask everything you need to know at once: one call takes up to 4 questions.
- The user can always answer in their own words, so don't add an option like "Other". They can also skip a question.
- If you recommend an option, put it first and add "(Recommended)" to its label.
- Give an option a preview when the user has to compare something concrete, such as mockups, code or configuration.`,
	promptSnippet: "Ask the user questions and wait for the answers",
	// pi's "model-only" is for tools that ask the user. The model has it declared even where
	// codemode's "only" setting hides the "direct" ones.
	exposure: "model-only",
	parameters: {
		type: "object",
		required: ["questions"],
		properties: {
			questions: {
				type: "array",
				minItems: 1,
				maxItems: 4,
				description: "The questions to ask",
				items: {
					type: "object",
					required: ["question", "header", "options"],
					properties: {
						question: {
							type: "string",
							description:
								"The complete question, clear and specific, ending with a question mark",
						},
						header: {
							type: "string",
							description:
								'A very short label for the question, at most 12 characters, such as "Library"',
						},
						multiSelect: {
							type: "boolean",
							default: false,
							description: "Whether the user can select more than one option",
						},
						options: {
							type: "array",
							minItems: 2,
							maxItems: 4,
							description: "The distinct choices to offer",
							items: {
								type: "object",
								required: ["label", "description"],
								properties: {
									label: {
										type: "string",
										description: "The choice itself, in 1 to 5 words",
									},
									description: {
										type: "string",
										description:
											"What it means or what happens if it is chosen",
									},
									preview: {
										type: "string",
										description:
											"What choosing it would give, such as a mockup or some code, as Markdown",
									},
								},
							},
						},
					},
				},
			},
		},
	},
	async execute(callId, { questions }, signal, _onUpdate, ctx) {
		const asked = JSON.stringify({
			call_id: callId,
			questions: questions.map(toSteadQuestion),
		});
		// It has no timeout: the user can take as long as they want.
		const reply = await ctx.ui.input(QUESTIONS_DIALOG, asked, { signal });
		if (reply === undefined) {
			throw new Error("The user stopped you before answering the questions.");
		}
		const details: Reply = JSON.parse(reply);
		const text =
			details.type === "dismissed"
				? "The user closed the questions without answering them and will reply in chat instead. " +
					"Don't ask them again. End your turn and wait for the user's message."
				: describeAnswers(questions, details.answers);
		return { content: [{ type: "text", text }], details };
	},
};

/** The id of a question or an option, which the model gives none: its position, from 1. */
function idAt(index: number): string {
	return String(index + 1);
}

/** A question the way Stead's `Question` has it. */
function toSteadQuestion(
	{ question, header, multiSelect, options }: AskInput["questions"][number],
	index: number,
) {
	return {
		id: idAt(index),
		header,
		text: question,
		options: options.map(({ label, description, preview }, index) => ({
			id: idAt(index),
			label,
			description,
			preview,
		})),
		multi_select: multiSelect ?? false,
		free_text: true,
		required: false,
	};
}

/** What the model reads about the user's answers, in the order of the questions. */
function describeAnswers(
	questions: AskInput["questions"],
	answers: Answer[],
): string {
	const described = questions.map(({ question, options }, index) => {
		const answer = answers.find((answer) => answer.question_id === idAt(index));
		const selected = options.filter((_option, index) =>
			answer?.selected?.includes(idAt(index)),
		);
		const lines = [`Question: ${question}`];
		if (selected.length > 0) {
			const labels = selected.map(({ label }) => label);
			lines.push(`Selected: ${labels.join(", ")}`);
		}
		if (answer?.text?.trim()) {
			lines.push(`In the user's own words: ${answer.text}`);
		}
		if (lines.length === 1) {
			lines.push("Skipped: the user chose not to answer this one.");
		}
		return lines.join("\n");
	});
	return ["The user replied to your questions.", ...described].join("\n\n");
}
