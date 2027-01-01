/** The parts of pi's extension API that the Stead extension uses, as of pi 1.10.0. */
declare module "@earendil-works/pi-coding-agent" {
	export const VERSION: string;

	export interface SessionEntry {
		type: string;
		id: string;
		parentId: string | null;
		message?: { role: string; timestamp: number };
	}

	export interface ReadonlySessionManager {
		getSessionId(): string;
		getLeafId(): string | null;
		getEntry(id: string): SessionEntry | undefined;
		getEntries(): SessionEntry[];
	}

	export interface SessionManager extends ReadonlySessionManager {
		branch(id: string): void;
		resetLeaf(): void;
		appendCustomEntry(customType: string, data?: unknown): string;
	}

	export interface ModelInfo {
		id: string;
		provider: string;
		api: string;
	}

	export interface ExtensionContext {
		mode: "tui" | "rpc" | "json" | "print";
		model?: ModelInfo;
		sessionManager: ReadonlySessionManager;
		ui: {
			setStatus(key: string, text: string | undefined): void;
			/** Resolves to `undefined` if the dialog is cancelled or `signal` aborts. */
			input(
				title: string,
				placeholder?: string,
				options?: { signal?: AbortSignal; timeout?: number },
			): Promise<string | undefined>;
		};
	}

	export interface ExtensionCommandContext extends ExtensionContext {
		waitForIdle(): Promise<void>;
		navigateTree(
			id: string,
			options: { summarize: boolean },
		): Promise<{ cancelled: boolean }>;
	}

	export interface ToolDefinition<Input> {
		name: string;
		label: string;
		description: string;
		/** Its line in the system prompt's list of tools. */
		promptSnippet?: string;
		/** A JSON schema. pi checks the arguments against it. */
		parameters: object;
		exposure?: "direct" | "model-only" | "codemode" | "deferred" | "hidden";
		/** The tool fails with what this throws. */
		execute(
			callId: string,
			input: Input,
			signal: AbortSignal | undefined,
			onUpdate: unknown,
			ctx: ExtensionContext,
		): Promise<{
			content: { type: "text"; text: string }[];
			details: unknown;
		}>;
	}

	export interface McpServerConfig {
		command?: string;
		args?: string[];
		env?: Record<string, string>;
		exposure?: "direct" | "codemode" | "deferred" | "hidden";
		timeout?: number;
	}

	export interface BeforeAgentStartEvent {
		type: "before_agent_start";
		prompt: string;
		systemPrompt: string;
		systemPromptOptions?: {
			sections: Record<string, string>;
		};
	}

	export interface ExtensionAPI {
		on(
			event: string,
			handler: (event: unknown, ctx: ExtensionContext) => unknown,
		): void;
		registerCommand(
			name: string,
			command: {
				description: string;
				handler: (args: string, ctx: ExtensionCommandContext) => Promise<void>;
			},
		): void;
		registerTool<Input>(tool: ToolDefinition<Input>): void;
		registerMcpServer?(name: string, config: McpServerConfig): void;
		registerFlag(
			name: string,
			options:
				| {
						description?: string;
						type: "boolean";
						default?: boolean;
				  }
				| {
						description?: string;
						type: "string";
						default?: string;
				  },
		): void;
		getFlag(name: string): boolean | string | undefined;
		getActiveTools(): string[];
		setActiveTools(names: string[]): void;
	}
}
