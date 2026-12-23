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

	export interface ExtensionContext {
		mode: "tui" | "rpc" | "json" | "print";
		sessionManager: ReadonlySessionManager;
		ui: {
			notify(message: string, type: "info" | "warning" | "error"): void;
			setStatus(key: string, text: string | undefined): void;
		};
	}

	export interface ExtensionCommandContext extends ExtensionContext {
		waitForIdle(): Promise<void>;
		navigateTree(
			id: string,
			options: { summarize: boolean },
		): Promise<{ cancelled: boolean }>;
	}

	export interface ExtensionAPI {
		on(
			event: string,
			handler: (event: { reason?: string }, ctx: ExtensionContext) => unknown,
		): void;
		registerCommand(
			name: string,
			command: {
				description: string;
				handler: (args: string, ctx: ExtensionCommandContext) => Promise<void>;
			},
		): void;
	}
}
