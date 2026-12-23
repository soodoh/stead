# 428: Harness quirks for tools, instructions, questions and background work

Gathered 2026-12-23 for [soodoh/stead#428](https://github.com/soodoh/stead/issues/428), part of [Map: Agent tools and control](https://github.com/soodoh/stead/issues/426). It is written per harness so it can become the maintained quirks page in `docs/`.

**How far to trust it.** Everything comes from reading docs, source, changelogs and the installed binaries' own help. No model was called. The only live check was one ACP `initialize` handshake with `agy` 1.6.2, which opens no session. Each harness fact is marked:

- **[P]**: from the harness's own docs, source, changelog or protocol schema.
- **[T3]**: known only from T3 Code's code or comments, so treat it as a lead.
- **[I]**: my inference.

**Status words** say how Stead's plan stands today: **covered**, **partly** or **gap**.

## Sources

| Source | Revision |
| --- | --- |
| T3 Code | [`9c40f39`](https://github.com/pingdotgg/t3code/tree/9c40f3923a1e1533d021d264ef7c9c517627d5da) |
| Claude Code | [docs](https://code.claude.com/docs/en/overview) on 2026-12-23, when 2.1.353 was installed here |
| pi | [`47d2394`](https://github.com/earendil-works/pi/tree/47d23946e158de9b983627774f027b2cebd39bb3); 1.10.0 installed here |
| Antigravity CLI (agy) | `agy changelog` (1.6.3 newest), [docs](https://antigravity.google/docs/ide/extensions/acp), and the 1.6.2 binary |
| ACP | [`15c44e1`](https://github.com/agentclientprotocol/agent-client-protocol/tree/15c44e1105511ca4459f8b6a1cd31b8eb92def58) (schema 1.26.1) |
| codex, codex-acp, claude-agent-acp | [`52baeae`](https://github.com/openai/codex/tree/52baeae2e1fde193e0f879f33ba5c5e39d385686), [`bcbec20`](https://github.com/agentclientprotocol/codex-acp/tree/bcbec20f3f0e80a5d4aa5d56e0726633705e7d9b), [`b97c001`](https://github.com/agentclientprotocol/claude-agent-acp/tree/b97c001e520436beea9bd398b0d907022f8ccaaf) |
| OpenCode, Gemini CLI | `a258b4a`, `2c4e541` |
| Stead | `main` at `531b1dd`, plus the specs and tickets linked below |

## 1. What needs to change in Stead's plan

Ordered by how soon it matters.

| # | Finding | Affects | Timing |
| --- | --- | --- | --- |
| 1 | **ACP questions aren't in the plan.** An agent may only send `elicitation/create` if the client advertises `elicitation.form`. Neither [#159](https://github.com/soodoh/stead/issues/159) nor [#95](https://github.com/soodoh/stead/issues/95) mentions elicitation. Without it, agy asks in plain chat instead | #159, [#162](https://github.com/soodoh/stead/issues/162) | M2, now |
| 2 | **Stead's question model is too small.** It has no option preview, required flag, default, selection limits or blocking flag, and one kind of dismissal. Each harness needs at least one of these | `request.rs`, [#152](https://github.com/soodoh/stead/issues/152), [#185](https://github.com/soodoh/stead/issues/185), [#235](https://github.com/soodoh/stead/issues/235) | M2, now |
| 3 | **pi hides Stead's tools by default.** A server added with `registerMcpServer` gets `codemode` exposure, so its tools aren't declared to the model. Stead must pass `exposure: "direct"` | [#171](https://github.com/soodoh/stead/issues/171) | M4 |
| 4 | **agy hides Stead's tools by default since 1.5.26.** It lazy-loads client MCP servers. Stead must mark tools `antigravity/alwaysLoad`, or name the server in `_meta.antigravity.eagerMcpServers` | #171, [#290](https://github.com/soodoh/stead/issues/290) | M4 |
| 5 | **Claude defers Stead's tools by default.** Key tools need `anthropic/alwaysLoad` | #290 | M4 |
| 6 | **Tools aren't annotated.** `readOnlyHint` changes approval behaviour in Claude, agy, Codex and T3's pi gate. #290's three kinds don't map onto it | #290, ADR 0012 | M4 |
| 7 | **The 10-minute hold is longer than some harnesses wait.** pi gives up after 60 s and agy after 3 minutes, by default | #171 | M4 |
| 8 | **ADR 0012 has agy's 10 KB limit wrong.** It applies to the *results* of tools loaded on demand, not to tool lists. So `thread_read` needs a result cap under 10 KB, and the 8 KB list test needs a new reason | ADR 0012, #290, [#120](https://github.com/soodoh/stead/issues/120) | with the ADR revision |
| 9 | **No channel is planned for Stead's instructions**, and adding a flag naively can drop the owner's own `--append-system-prompt` | #95, the launch specs | with the instructions ticket |
| 10 | **"Turn ended" doesn't mean "work ended".** A Delegated thread is archived, and would wake its parent, when its Turn ends, even if its background work is still running | #120, [#293](https://github.com/soodoh/stead/issues/293) | M4 |
| 11 | **Nothing protects background work when Steady replaces a process** for a profile change, Takeover or stale session | [#97](https://github.com/soodoh/stead/issues/97) | M2 |

## 2. The "must answer" list in tables

### Appended instructions

| Harness | Channel | Survives compaction | Size limit |
| --- | --- | --- | --- |
| Claude | `--append-system-prompt` or `--append-system-prompt-file` | Yes **[P]** | None documented |
| pi | a section added in the extension's `before_agent_start`, or `--append-system-prompt` | Yes **[P]** | None documented |
| agy | `_meta.antigravity.systemPrompt.append` on session setup | Not documented; likely, as it's the system prompt **[I]** | None documented |
| Generic ACP | `systemPrompt` on `session/new`, `load` and `resume`, only if advertised | Up to the agent; the spec says it should have system-level precedence | Up to the agent, which must return an error if it's too long |
| ACP without that capability | text in the first prompt | **No.** Send it again after compaction | None |
| Codex (native) | `additionalContext`, or developer instructions | Yes from 0.171; before that, T3 re-injects it **[T3]** | 10,000 tokens per value on `main` **[P]** |

A 1 KB text fits every limit found.

### How tools are listed

| Harness | Default for Stead's server | Make a tool always visible | Result limit | Tool-call timeout |
| --- | --- | --- | --- | --- |
| Claude | Deferred: name only, found with `ToolSearch` | `_meta["anthropic/alwaysLoad"]: true` | 25,000 tokens or 50,000 characters, then saved to a file | about 28 h; stdio aborts after 30 min with no response or progress |
| pi | `codemode`: callable only from scripts | `exposure: "direct"` | 20 KB, with the middle cut out | 60 s; progress resets it |
| agy | Lazy: name only, called through `call_mcp_tool` | `_meta["antigravity/alwaysLoad"]: true`, or `eagerMcpServers` | 10 KB for on-demand tools, then saved to a file | 3 min |
| Generic ACP | Up to the agent | No standard way | Unknown | Unknown |
| Codex | Depends on model and mode | per-server `omit_tools_from` **[T3]** | Not checked | 300 s on `main` |

### Questions

| Harness | Multi-select | Previews | Free text | Attachments | Async | Dismissal |
| --- | --- | --- | --- | --- | --- | --- |
| Claude | Yes | Yes | Yes, per question or one general reply | No | No | `skipped`, `replied_in_chat` or `dismissed` |
| pi | No | No | `input` and `editor` dialogs | No | No | `cancelled: true` |
| agy | Yes | No | Yes, a paired "Other" field | No | No | ACP `decline` or `cancel` |
| ACP elicitation | Yes | No standard field | Yes | No | v2 allows one while idle | `decline` or `cancel` |
| Codex | No | No | `isOther`, plus `isSecret` | No | **Yes** | Async ones can be ignored |
| OpenCode | Yes | No | Yes | No | No | Reject |
| Cursor/Grok (SDK) | none **[T3]** | | | | | |

No harness has a native attachment on an answer. T3 uploads the file and adds its path to the answer text.

### Waking an idle session, and work that outlives a Turn

| Harness | Can an idle session take a new message? | What happens to work that outlives the Turn |
| --- | --- | --- |
| Claude | Yes: a user message on stdin | It keeps running, and its end starts a new Turn by itself |
| pi | Yes: RPC `prompt` | pi has no background shell of its own. An extension can start a Turn at any time |
| agy | Yes: `session/prompt` | Since 1.5.15 the prompt stays open until non-daemon work ends. Daemon tasks let it end, and can wake it later |
| ACP v2 | Yes: `session/prompt` | Defined: `idle` with a `background` list, then `running` when the agent starts by itself |
| ACP v1 | Yes: `session/prompt` | Undefined, so it varies by agent |
| Codex | Yes: `turn/start` | Active goals continue by themselves **[T3]** |

So **every harness can be woken by sending an ordinary message to its live process**, and "wake the parent" needs no harness-specific mechanism. Assume that background work the harness tracks ends with the harness process **[I]**.

## 3. Claude

### Instructions

- **`--append-system-prompt` keeps the default prompt and adds to it** **[P]** ([flags](https://code.claude.com/docs/en/cli-reference#system-prompt-flags)). The system prompt still applies after compaction **[P]** ([what survives](https://code.claude.com/docs/en/context-window#what-survives-compaction)).
  - T3: appends its text through the SDK's preset `append` ([ClaudeAdapter.ts:3079](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/apps/server/src/orchestration-v2/Adapters/ClaudeAdapter.ts#L3079-L3102)).
  - Stead: **gap**. The launch spec has no instructions field.
- **Changed text isn't seen on resume.** Claude records the system prompt on a session's first request and reuses it until the next compaction **[P]** ([change the prompt](https://code.claude.com/docs/en/agent-sdk/modifying-system-prompts#change-the-prompt-of-an-existing-session)). So a Stead upgrade or a flipped off switch reaches old Threads late. `--system-prompt-snapshot off` avoids that, at the cost of rebuilding the prompt on every request.
  - Stead: **gap**. Document it on the setting. It isn't worth working around.
- **The owner's own append flag can be lost.** Stead puts profile arguments first and its own flags after them, relying on the last repeat winning. A second `--append-system-prompt` would then replace the profile's **[I]**. The inline and file forms do combine, from 2.1.283 **[P]**.
  - T3: parses the user's launch arguments and joins their text to its own ([ClaudeAdapter.ts:2950](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/apps/server/src/orchestration-v2/Adapters/ClaudeAdapter.ts#L2950-L2956)).
  - Stead: **gap**. Merge the values.
- **Native Subagents don't get the text** **[T3]**. They start from their task, so T3 adds text with a `SubagentStart` hook ([ClaudeAdapter.ts:2882](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/apps/server/src/orchestration-v2/Adapters/ClaudeAdapter.ts#L2882-L2891)). Stead doesn't need this for a text about delegation.

### Tools

- **MCP tools are deferred.** At start Claude sees only names and the server's instructions **[P]** ([tool search](https://code.claude.com/docs/en/mcp#scale-with-mcp-tool-search)). `_meta["anthropic/alwaysLoad"]: true` on a tool loads it upfront.
  - T3: marks three tools, because agents that don't load them guess their arguments or ask for secrets in chat: `t3_background_wait` ([tools.ts:174](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/apps/server/src/mcp/toolkits/orchestrator/tools.ts#L174-L175)), `request_secret` ([tools.ts:227](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/apps/server/src/mcp/toolkits/orchestrator/tools.ts#L227-L228)) and `send_to_user` ([tools.ts:37](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/apps/server/src/mcp/toolkits/message/tools.ts#L37-L38)).
  - Stead: **gap**. With at most about ten tools, marking all of them is reasonable. At least `submit_output`, `delegate_task` and `request_secret` need it.
- **`ENABLE_TOOL_SEARCH=auto` loads schemas in full while they're small** **[P]**. T3 turns `auto` into `true` ([ClaudeAdapter.ts:2763](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/apps/server/src/orchestration-v2/Adapters/ClaudeAdapter.ts#L2763-L2772)). Stead shouldn't touch it: covered by leaving profiles alone.
- **Long descriptions are cut.** An upfront tool's description and the server's instructions are cut at 4,096 characters, and a deferred tool's at 16,384 **[P]** ([limits](https://code.claude.com/docs/en/mcp#for-mcp-server-authors)).
  - Stead: **partly**. `delegate_task`'s description lists every profile, and the test measures only the whole list. Add a 4,096-character limit per description, with the guidance before the profile list.
- **Results are capped** at 25,000 tokens, or 50,000 characters of text, then saved to a file **[P]** ([output limits](https://code.claude.com/docs/en/mcp#mcp-output-limits-and-warnings)). Covered if results stay under agy's 10 KB.
- **Plan mode looks at `readOnlyHint`, but the hint doesn't approve the call.**
  - While planning, calls to tools marked read-only go to auto mode's classifier or to the permission callback, *when no allow rule approves them* **[P]** ([plan mode](https://code.claude.com/docs/en/agent-sdk/permissions#plan-mode-plan)). The docs don't say what happens to unmarked tools. T3 says plan mode blocks them ([tools.ts:171](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/apps/server/src/mcp/toolkits/orchestrator/tools.ts#L171-L172)) **[T3]**.
  - T3 does both things: it marks tools that change only its own state as read-only, including `t3_submit_output` ([tools.ts:268](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/apps/server/src/mcp/toolkits/thread/tools.ts#L268-L277)), and it pre-approves its server with an allow rule ([ClaudeAdapter.ts:3216](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/apps/server/src/orchestration-v2/Adapters/ClaudeAdapter.ts#L3216-L3239)).
  - Stead: **gap**. ADR 0012 promises that own-records and read tools work in plan mode, but #290 only enforces that in Steady. Claude can stop the call before Steady sees it. Mark both kinds `readOnlyHint: true`, and pass `--allowedTools mcp__stead__*`. Steady still checks every call.
- **`readOnlyHint` also lets Claude run calls in parallel**, and `idempotentHint` lets it repeat a call after a lost HTTP connection **[P]**. Handlers must be safe to run in parallel.
- **Starting up.** With `-p --mcp-config`, the first Turn waits up to 30 s for the server **[P]**. Covered: `steady mcp` answers from its cache.
- **Timeouts.** A stdio tool may take about 28 hours, but Claude aborts a call that sends no response or progress for 30 minutes **[P]** ([variables](https://code.claude.com/docs/en/env-vars)). T3 raises its limit to 65 minutes, because `request_secret` can wait an hour ([ClaudeAdapter.ts:3213](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/apps/server/src/orchestration-v2/Adapters/ClaudeAdapter.ts#L3213-L3214)). `MCP_TOOL_TIMEOUT` in a profile can shorten it.
- In a non-interactive session, long MCP calls don't move to the background. In the TUI they do after 2 minutes **[P]**, so a Takeover session behaves differently.

### Questions

`AskUserQuestion` arrives through the permission callback **[P]** ([handle questions](https://code.claude.com/docs/en/agent-sdk/user-input#handle-clarifying-questions)).

- **Shape:** 1 to 4 questions, each with 2 to 4 options, a header, and `multiSelect`. Answers are keyed by question text.
- **Previews:** an option can carry a `preview`. The docs say it's absent unless `toolConfig.askUserQuestion.previewFormat` is set. T3 never sets that, yet passes previews through ([ClaudeAdapter.ts:6502](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/apps/server/src/orchestration-v2/Adapters/ClaudeAdapter.ts#L6502-L6504)). How the raw CLI wire enables them is unverified.
  - Stead: **gap**. `QuestionOption` has no preview. Add an optional Markdown field.
- **Free text:** either as one question's answer, or as `response` for a general reply.
- **Dismissal:** `annotations[question].unanswered` is `skipped`, `replied_in_chat` or `dismissed`, but only when the session lists `ask_user_question_unanswered_v1` **[P]** ([tool types](https://code.claude.com/docs/en/agent-sdk/typescript#askuserquestion-2)).
  - T3: refuses to dismiss a blocking question: "Answer it or stop the turn" ([Orchestrator.ts:14272](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/apps/server/src/orchestration-v2/Orchestrator.ts#L14272-L14277)).
  - Stead: **partly**. `dismiss_question` always means "replied in chat". It needs a reason, and an unanswered question in a set needs `skipped`. #152 needs a fallback for sessions without the capability.
- **Who can ask:** Subagents can't **[P]**. By default a question waits forever.
- T3 joins multi-select answers with `", "` ([ClaudeAdapter.ts:6521](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/apps/server/src/orchestration-v2/Adapters/ClaudeAdapter.ts#L6521-L6534)). The docs also accept an array.

### Background work and waking

- **A message to an idle session starts a Turn. During a Turn, `priority` decides** **[P]** ([`SDKUserMessage`](https://code.claude.com/docs/en/agent-sdk/typescript#sdkusermessage)):
  - `next`, the default, joins the Turn after the running tools finish;
  - `later` waits for a new Turn;
  - `now` interrupts, unless it has a `uuid` and `origin: {kind: "human"}`. Then, from 2.1.286, work that can continue moves to the background and Claude reads the message in the same Turn.
  - T3: moves long-running tools to the background itself when the user steers ([ClaudeAdapter.ts:11508](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/apps/server/src/orchestration-v2/Adapters/ClaudeAdapter.ts#L11508-L11557)), and tells Claude that the resulting "backgrounded by user" text doesn't come from the user ([ClaudeAdapter.ts:2866](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/apps/server/src/orchestration-v2/Adapters/ClaudeAdapter.ts#L2866-L2869)).
  - Stead: **partly**. #152 has steering by priority. The human-origin form does T3's work natively, so prefer it.
- **Claude starts Turns by itself** when a background task ends, a Monitor reports, or a wakeup or cron job fires. The `result` has `origin.kind: "task-notification"` for a finished task. Several finished tasks can share one Turn, which gives several `result` messages, some empty with `num_turns: 0` **[P]** ([message origin](https://code.claude.com/docs/en/agent-sdk/typescript#sdkmessageorigin)). A Monitor event gives no such notice **[T3]** ([ClaudeAdapter.ts:7539](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/apps/server/src/orchestration-v2/Adapters/ClaudeAdapter.ts#L7539-L7541)).
  - Stead: **partly**. The adapter already starts a Turn on any activity outside a Subagent. The empty results need a fixture, or they become empty Turns.
- **What is still running** comes from `background_tasks_changed` and the `Stop` hook's list. `ScheduleWakeup` appears in neither, only in its own tool result **[T3]** ([ClaudeAdapter.ts:7526](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/apps/server/src/orchestration-v2/Adapters/ClaudeAdapter.ts#L7526-L7534)).
  - Stead: **gap**. The wire layer names `BackgroundTasksChanged`, but no Harness event carries it, so Steady can't tell "idle" from "idle with work running".
- **Background work dies with the process.** T3 records what a restart cancelled so it can tell the agent ([RestartBackgroundNote.ts](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/apps/server/src/orchestration-v2/RestartBackgroundNote.ts)). Stead: holders cover a Steady restart. Planned replacements are a **gap** (finding 11).
- **Text before a tool call may arrive only as a summary** on Claude 5.1 and later **[T3]** ([tools.ts:9](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/apps/server/src/mcp/toolkits/message/tools.ts#L9-L10)). That's why T3 has `send_to_user`, which Stead's roadmap marks "never". Worth another look, since the owner can miss text a question refers to.

## 4. pi

### Instructions

- **Use `systemPromptOptions.sections` in `before_agent_start`.** pi compares sections with what the model already has and sends only the changes. Returning `systemPrompt` replaces the whole prompt and misses the cache when it changes **[P]** ([extensions.md](https://github.com/earendil-works/pi/blob/47d23946e158de9b983627774f027b2cebd39bb3/packages/coding-agent/docs/extensions.md#L657)).
  - It survives compaction: the compaction entry stores a complete system prompt checkpoint **[P]** ([session-format.md](https://github.com/earendil-works/pi/blob/47d23946e158de9b983627774f027b2cebd39bb3/packages/coding-agent/docs/session-format.md#L125-L134)).
  - `--append-system-prompt` also works and is repeatable, so it wouldn't displace the owner's.
  - T3: sets a section, and falls back to appending when the prompt is forced ([mcpExtension.ts:840](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/packages/provider-pi/src/server/mcpExtension.ts#L840-L862)). It keeps the text out of the prompt so leading slash commands still expand.
  - Stead: **gap**, but easy, as the Stead pi extension already exists in the plan.

### Tools

- **`registerMcpServer` defaults to `codemode` exposure**: callable from `codemode` scripts, but not declared to the model **[P]** ([mcp.md](https://github.com/earendil-works/pi/blob/47d23946e158de9b983627774f027b2cebd39bb3/packages/coding-agent/docs/mcp.md#L218-L235)). `direct` declares a tool, `deferred` needs `tool_search`, and `hidden` removes it.
  - T3: registers its own tools instead of using `registerMcpServer`. Three are direct and the rest deferred ([mcpExtension.ts:658](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/packages/provider-pi/src/server/mcpExtension.ts#L658-L691)). It turns deferral off when pi's own `tool_search` is missing, and loads everything for `openai-completions` models, whose gateways can drop calls to undeclared tools ([mcpExtension.ts:770](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/packages/provider-pi/src/server/mcpExtension.ts#L770-L788)).
  - Stead: **gap**. #171 names `registerMcpServer` but not the exposure. Pass `exposure: "direct"`.
- **The first prompt waits up to 10 s, and only for `direct` servers** **[P]**. Another reason for `direct`.
- **Timeout: 60 s per request**, reset by progress notifications, and set with `timeout` **[P]**.
  - Stead: **gap**. Pass a `timeout` longer than the 10-minute hold.
- **Results over 20 KB lose their middle** **[P]**.
- **Names can collide.** An `mcp.json` server called `stead` wins over the extension's **[P]**. `--no-mcp` in a profile removes Stead's tools.
- **`annotations` don't change pi itself**, but permission extensions can read them. T3's gate lets read-only tools through ([mcpExtension.ts:601](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/packages/provider-pi/src/server/mcpExtension.ts#L601-L628)). That matters for the later pi approval extension.

### Questions

- **pi has no question tool of its own.** Extensions open four blocking dialogs over RPC: `select`, `confirm`, `input` and `editor`, each answered with a value or `cancelled: true` **[P]** ([rpc-extension-ui.md](https://github.com/earendil-works/pi/blob/47d23946e158de9b983627774f027b2cebd39bb3/packages/coding-agent/docs/rpc-extension-ui.md)).
- A dialog can have a `timeout`, after which pi answers itself. `select` options are plain strings, so there are no descriptions or multi-select.
- T3 maps `confirm` to an approval and the rest to questions ([adapter.ts:2021](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/packages/provider-pi/src/server/adapter.ts#L2021-L2050), [adapter.ts:5593](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/packages/provider-pi/src/server/adapter.ts#L5593-L5630)). It special-cases one community extension, whose "Type something." option opens a second dialog ([adapter.ts:387](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/packages/provider-pi/src/server/adapter.ts#L387-L395)).
- Stead: **partly**. [#156](https://github.com/soodoh/stead/issues/156) keeps dialogs across restarts. It doesn't cover `editor`'s prefilled text (no default in `Question`), the timeout, or empty answers.
- **pi Threads can't ask structured questions unless an extension adds that.** Hiding it is right under ADR 0005.

### Background work and waking

- **`prompt` over RPC wakes an idle pi.** While it runs, `prompt` needs `streamingBehavior`, or use `steer` or `follow_up` **[P]** ([rpc-commands.md](https://github.com/earendil-works/pi/blob/47d23946e158de9b983627774f027b2cebd39bb3/packages/coding-agent/docs/rpc-commands.md#L23-L87)).
- **Wait for `agent_settled`, not `agent_end`.** Retries, compaction and queued messages can follow `agent_end` **[P]**.
- **Extensions can start a Turn on an idle session** with `sendMessage(..., {triggerTurn: true})` **[P]**. T3 adopts these as Turns, and kills pi when it can't ([adapter.ts:2528](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/packages/provider-pi/src/server/adapter.ts#L2528-L2573)). Stead: **partly**; #156 should say that an `agent_start` with no prompt starts a Turn.
- **pi rejects prompts during compaction** (1.4.0) **[T3]** ([adapter.ts:405](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/packages/provider-pi/src/server/adapter.ts#L405-L406)). A parent wake sent then must be retried.

## 5. agy (Antigravity over ACP v1)

### Instructions

- **`_meta.antigravity.systemPrompt.append` on session setup.** agy 1.6.2 advertises `agentCapabilities._meta.antigravity.systemPrompt.append: true` **[P]** (handshake). It doesn't advertise ACP's standard `sessionCapabilities.systemPrompt`.
  - T3: uses it only for its pull request text ([AntigravityAcpSupport.ts:99](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/apps/server/src/provider/acp/AntigravityAcpSupport.ts#L99-L127), [AntigravityAdapter.ts:221](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/apps/server/src/orchestration-v2/Adapters/AntigravityAdapter.ts#L221)). The rest goes in the first prompt and is sent again after a compaction.
  - Stead: **gap**. It's a small addition to the agy flavor (#162).
- Whether the text survives compaction or `session/resume` is undocumented. Send it on both.
- Don't write rules into `~/.gemini`. They would apply to every agy session, and compete for a 20,000-token rules budget **[P]** ([rules](https://antigravity.google/docs/rules)).

### Tools

- **Client MCP servers are lazy since 1.5.26.** The model sees tool names, reads each schema from a file, and calls through `call_mcp_tool` **[P]** (changelog 1.5.26, [tool loading](https://antigravity.google/docs/mcp#tool-loading-lazy-vs-eager)). To load eagerly: `_meta.antigravity.eagerMcpServers` or `forceAllToolsEager` on the session, or `_meta["antigravity/alwaysLoad"]: true` on a tool, which works from 1.3.3.
  - T3: names its server eager ([AntigravityAdapter.ts:222](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/apps/server/src/orchestration-v2/Adapters/AntigravityAdapter.ts#L222)).
  - Stead: **gap**. The per-tool mark is simplest, since the same `tools_cache` can carry Claude's mark too.
- **What the 10 KB limit really is.** Results of on-demand MCP tools up to 10 KB go straight to the agent, and larger ones are saved to a file **[P]** (changelog 1.4.7). T3's comment also says *results* ([McpToolExposure.ts:18](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/apps/server/src/mcp/McpToolExposure.ts#L18-L19)). ADR 0012 says agy "truncates tool lists around 10 KB", which I found no source for. Large eager tool lists had a different problem: they could exceed a token budget and drop tools **[P]** (1.5.26).
  - Stead: **wrong premise**. An 8 KB list is still a sensible budget, but the hard limit belongs on results.
- **Timeout: 3 minutes per call** by default, set with `timeoutSeconds` in `mcp_config.json` **[P]** ([timeouts](https://antigravity.google/docs/mcp#mcp-server-timeouts)). I found no way to set it for a server passed over ACP.
  - Stead: **gap**. Keep the hold under 3 minutes for agy. `request_secret` can't block for long, so it should return at once and wake the agent with the outcome.
- **agy asks for a display-only `toolSummary` on each MCP call, and models copy it into proxied arguments** **[T3]** ([McpHttpServer.ts:1799](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/apps/server/src/mcp/McpHttpServer.ts#L1799-L1814)). Steady must ignore unknown arguments, or at least that one.
- **Approvals:** in Auto mode, 1.6.0 approves tools with `readOnlyHint: true` on consumer accounts **[P]**. T3 recognises its own tools by the request's title, and approves them in its Auto and Auto-accept-edits modes ([AntigravityAcpSupport.ts:237](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/apps/server/src/provider/acp/AntigravityAcpSupport.ts#L237-L292)).
  - Stead: **gap**. Nothing says who approves `stead` tools on a supervised ACP Thread. Without a rule, the owner gets a prompt for `submit_output`.

### Questions

- **Questions are ACP form elicitations.** Clients without support get them in chat **[P]** ([ACP guide](https://antigravity.google/docs/ide/extensions/acp#work-with-the-agent)).
- **The form's shape** **[T3]** ([AntigravityProtocol.ts:297](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/apps/server/src/provider/acp/AntigravityProtocol.ts#L297-L329)): question `qN` with a paired `qN_other` text field, the question in the field's `title`, option values `"1"`, `"2"`, and keys in lexical order, so `q10` comes before `q2`.
- Some questions arrive as permission requests with only fixed options **[T3]** ([AntigravityProtocol.ts:158](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/apps/server/src/provider/acp/AntigravityProtocol.ts#L158-L184)).
- Since 1.6.0, Subagents don't ask questions by default **[P]**.
- Stead: **gap** (finding 1). #162 also needs the `qN` pairing and numeric ordering.
- Steering an agy Turn with an open question once failed the Turn ([#28](https://github.com/soodoh/stead/issues/28)). **Covered**: Steady refuses the steer.

### Background work and waking

- **Since 1.5.15, `session/prompt` stays open** while non-daemon background tasks or subagents run. Daemon tasks, such as a dev server, let the Turn end **[P]**.
  - Stead: **partly**. #120's `quiet` option assumes that agy ends a Turn while work runs. That's now true only for daemon tasks and older versions.
- **agy can wake with no prompt open**, streaming replies, tool calls and permission requests **[P]** (1.5.10). No prompt response ever ends that reply, so T3 ends it when a `usage_update` arrives ([AntigravityAdapter.ts:430](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/apps/server/src/orchestration-v2/Adapters/AntigravityAdapter.ts#L430-L443)) **[T3]**.
  - Stead: **gap**. #162 has no rule for starting or ending such a Turn.
- **Cancelling a prompt stops the session's subagents and background tasks** **[P]** (1.5.10). So Stop and "interrupt and send" lose them. Steering with a second prompt doesn't.
- agy sometimes loses the wake for a finished command. T3 gives up after 30 minutes **[T3]** (same lines).

## 6. Generic ACP

### Instructions

- **ACP now has a standard field.** `systemPrompt: {mode: "append", content: [...]}` on `session/new`, `load` and `resume`, allowed only when the agent advertises `sessionCapabilities.systemPrompt` **[P]** ([session-setup.mdx](https://github.com/agentclientprotocol/agent-client-protocol/blob/15c44e1105511ca4459f8b6a1cd31b8eb92def58/docs/protocol/v1/session-setup.mdx#L364-L430)). It's stable in v1.
  - claude-agent-acp and codex-acp advertise it ([client-system-prompt.ts](https://github.com/agentclientprotocol/claude-agent-acp/blob/b97c001e520436beea9bd398b0d907022f8ccaaf/src/client-system-prompt.ts#L22-L26), [CodexAcpServer.ts:995](https://github.com/agentclientprotocol/codex-acp/blob/bcbec20f3f0e80a5d4aa5d56e0726633705e7d9b/src/CodexAcpServer.ts#L988-L998)). agy, OpenCode and Gemini CLI don't.
  - T3 doesn't use it. Its comment says that ACP lacks such a field ([orchestrationInstructions.ts:117](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/packages/provider-core/src/server/orchestrationInstructions.ts#L117)).
  - Stead: **gap**. Use it where advertised.
- **Fallback: put the text in the first prompt.** T3 wraps it and sends it again after a compaction or a mode change ([orchestrationInstructions.ts:118](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/packages/provider-core/src/server/orchestrationInstructions.ts#L118-L149), [adapter.ts:11223](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/packages/provider-acp/src/server/adapter.ts#L11223-L11231)). It must skip prompts that start with a slash command, and strip the wrapper from echoes and replayed history.
- **Another option: MCP server `instructions`.** Claude shows them, agy writes them to a file, and pi uses their first line. ACP agents vary, so it's a supplement at most.

### Tools

- **Agents must support stdio MCP servers** **[P]** ([session-setup.mdx:463](https://github.com/agentclientprotocol/agent-client-protocol/blob/15c44e1105511ca4459f8b6a1cd31b8eb92def58/docs/protocol/v1/session-setup.mdx#L463-L471)). In practice **[T3]**:
  - Copilot CLI 1.0.105 rejects stdio servers from the client ([adapter.ts:255](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/packages/provider-acp-registry/src/server/adapter.ts#L255-L259));
  - codex-acp 1.2.0 and pi-acp drop HTTP servers ([adapter.ts:1270](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/packages/provider-acp/src/server/adapter.ts#L1270));
  - some agents accept the server and never show its tools. T3 names none, and tells those agents to call tools through a terminal command ([orchestrationInstructions.ts:97](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/packages/provider-core/src/server/orchestrationInstructions.ts#L97-L99)).
  - Stead: **partly**. stdio only is right by the spec, but **Copilot would get no Stead tools**, so delegation and `submit_output` would fail there. A `stead` CLI form of those tools would cover both cases.
- **T3 assumes other ACP agents can't defer tools.** It gives them a few tools plus `tool_search` and `tool_call` ([adapter.ts:271](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/packages/provider-acp-registry/src/server/adapter.ts#L271-L272)). With about ten tools, Stead doesn't need that: **covered**.

### Questions

- **Elicitation is stable in v1 and v2** **[P]** ([elicitation.mdx](https://github.com/agentclientprotocol/agent-client-protocol/blob/15c44e1105511ca4459f8b6a1cd31b8eb92def58/docs/protocol/v1/elicitation.mdx)). A form is a flat JSON Schema of strings, numbers, booleans, single choices and multiple choices.
- **Capabilities must be explicit:** `{}` means none. Send `elicitation: {form: {}}`. The client must offer both *decline* and *cancel*.
- **Forms may never ask for secrets.** Those need URL mode, so `request_secret` can't be built on a form.
- T3's parser shows the edge cases: duplicate labels, optional fields, minimum and maximum selections, numbers and a `<id>_other` companion ([elicitationForm.ts:109](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/packages/provider-acp/src/server/elicitationForm.ts#L109-L161), [elicitationForm.ts:301](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/packages/provider-acp/src/server/elicitationForm.ts#L301-L313)). It declines forms it can't show. Droid, omp and OpenCode need their own mappings ([adapter.ts:276](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/packages/provider-acp-registry/src/server/adapter.ts#L276-L282)).
- Stead: **gap** (findings 1 and 2).

### Background work and waking

- **v2 defines it.** `state_update` reports `running`, `requires_action` or `idle`, with a `background` list. Work can start without a prompt **[P]** ([prompt-lifecycle.mdx](https://github.com/agentclientprotocol/agent-client-protocol/blob/15c44e1105511ca4459f8b6a1cd31b8eb92def58/docs/protocol/v2/prompt-lifecycle.mdx#L162-L237)). In v2, a prompt's response doesn't mean the work ended.
- **v1 doesn't.** A session update after the prompt response is allowed, but nothing says when that work ends. T3 enables extra handling per agent: agy, Hermes and Copilot ([adapter.ts:307](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/packages/provider-acp-registry/src/server/adapter.ts#L307-L337)).
- Stead: **partly**. [#158](https://github.com/soodoh/stead/issues/158) and #159 should map v2's states to Turns, including Turns without a prompt. For v1, log late updates and attach them to the last Turn.

## 7. The others, briefly

### Codex (through codex-acp in v1; native is L2)

- **Instructions:** codex-acp takes ACP's `systemPrompt`, append only **[P]** ([ClientSystemPrompt.ts](https://github.com/agentclientprotocol/codex-acp/blob/bcbec20f3f0e80a5d4aa5d56e0726633705e7d9b/src/ClientSystemPrompt.ts)). Natively, T3 uses `additionalContext`, since mode text overrides `developer_instructions` ([CodexDeveloperInstructions.ts:42](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/apps/server/src/provider/CodexDeveloperInstructions.ts#L42-L66)). T3 splits it at 4,000 bytes for a 1,000-token limit. Codex's `main` now allows 10,000 tokens per value **[P]** ([additional_context.rs:31](https://github.com/openai/codex/blob/52baeae2e1fde193e0f879f33ba5c5e39d385686/codex-rs/core/src/context/world_state/additional_context.rs#L31)).
- **Compaction:** T3 injects the text again on versions before 0.171 ([CodexAdapter.ts:2547](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/apps/server/src/orchestration-v2/Adapters/CodexAdapter.ts#L2547-L2577)) **[T3]**.
- **Tools:** in Code Mode the model keeps polling a blocking call, so T3 registers a second server for `delegate_task` and `t3_thread_wait`, hidden from Code Mode ([CodexAdapter.ts:1942](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/apps/server/src/orchestration-v2/Adapters/CodexAdapter.ts#L1942-L1952)) **[T3]**. This would affect `task_status` with `wait`.
- **Approval:** a tool needs approval unless it's marked read-only, or both `destructiveHint: false` and `openWorldHint: false`. Missing hints count as destructive **[P]** ([mcp_tool_call.rs:3208](https://github.com/openai/codex/blob/52baeae2e1fde193e0f879f33ba5c5e39d385686/codex-rs/core/src/mcp_tool_call.rs#L3208-L3223)). So set every hint explicitly.
- **Questions:** options, `isOther` and `isSecret`, but no multi-select **[P]** ([item.rs:2066](https://github.com/openai/codex/blob/52baeae2e1fde193e0f879f33ba5c5e39d385686/codex-rs/app-server-protocol/src/protocol/v2/item.rs#L2066-L2090)). It can also ask **without blocking**, as a message with `delivery: "async"`. The answer goes back as a normal message, which steers or starts a Turn ([CodexAdapter.ts:7142](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/apps/server/src/orchestration-v2/Adapters/CodexAdapter.ts#L7142-L7170)). codex-acp turns these into elicitations ([CodexAsyncQuestions.ts](https://github.com/agentclientprotocol/codex-acp/blob/bcbec20f3f0e80a5d4aa5d56e0726633705e7d9b/src/CodexAsyncQuestions.ts#L1-L17)).
  - Stead: **gap**. #97 refuses a steer and sets `waiting_on_user` while any question is open. An async question must do neither.
- **Goals** start new Turns by themselves. T3 pauses one while a delegated task will wake the Thread ([CodexAdapter.ts:8069](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/apps/server/src/orchestration-v2/Adapters/CodexAdapter.ts#L8069-L8089)).

### OpenCode (ACP in v1; native is L2)

- `opencode acp` accepts HTTP MCP servers and advertises no `systemPrompt` **[P]** ([service.ts](https://github.com/anomalyco/opencode/blob/a258b4aceb3fbf8db1320445545d0a7ebd911a4b/packages/cli/src/acp/service.ts#L147-L149)), so it needs the first-prompt fallback.
- Natively, T3 sets a system prompt ([adapter.ts:1332](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/packages/provider-opencode/src/server/adapter.ts#L1332-L1336)), on 2.x as a keyed instruction entry ([v2/adapter.ts:5066](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/packages/provider-opencode/src/server/v2/adapter.ts#L5066-L5091)). Questions support multi-select and custom answers ([adapter.ts:2453](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/packages/provider-opencode/src/server/adapter.ts#L2453-L2460)).

### Cursor and Grok Build

- T3 drives both through Cursor's SDK, so its code says little about their ACP modes. Instructions go in the prompt, and are lost on compaction ([adapter.ts:3059](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/packages/provider-cursor/src/server/adapter.ts#L3059-L3077)).
- The SDK has no structured questions and no approvals ([capabilities.ts:51](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/packages/provider-cursor/src/server/capabilities.ts#L51-L66)) **[T3]**.
- A team MCP policy can block injected servers ([CursorAgentSdk.ts:70](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/packages/provider-cursor/src/server/CursorAgentSdk.ts#L70-L78)) **[T3]**. If ACP does the same, show a notice.

### Kiro

- MCP servers can be passed to ACP sessions **[P]** ([Kiro ACP](https://kiro.dev/docs/cli/acp/)). T3 uses its search proxy ([adapter.ts:519](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/packages/provider-kiro/src/server/adapter.ts#L519)).
- **[T3]** The user's hooks load only if the client opts in ([adapter.ts:520](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/packages/provider-kiro/src/server/adapter.ts#L520-L523)). A cancel sent just after a prompt can be ignored ([adapter.ts:544](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/packages/provider-kiro/src/server/adapter.ts#L544-L546)).

### fx

- **[T3]** A second prompt steers only with `_meta: {fx: {steer: true}}` ([adapter.ts:259](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/packages/provider-fx/src/server/adapter.ts#L259-L260)). The user's own MCP servers need `profileMcpServers: true` ([acpSupport.ts:45](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/packages/provider-fx/src/server/acpSupport.ts#L45)), so without it **Stead's "additive" promise may fail on fx**.
- **[T3]** fx doesn't forward Subagents' permission prompts, so they stall in supervised mode ([providers-fx.md](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/docs/user/providers-fx.md#L38)).

### Muse

- T3 uses its SDK, not ACP. There, an unreachable MCP server fails the run unless it's `mode: "optional"` ([adapter.ts:1902](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/packages/provider-muse/src/server/adapter.ts#L1902-L1912)) **[T3]**. Its questions support multi-select ([adapter.ts:1234](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/packages/provider-muse/src/server/adapter.ts#L1234-L1242)). I didn't check its ACP mode.

## 8. Rules that hold for every harness

1. **Annotate every tool fully.** Own-records and read tools: `readOnlyHint: true`, `destructiveHint: false`, `openWorldHint: false`. Writes: all hints explicit. T3 also marks tools that change only its own records as read-only, so there's precedent.
2. **Send both always-load marks.** `_meta` can hold `anthropic/alwaysLoad` and `antigravity/alwaysLoad` in the one list. pi needs `exposure: "direct"` instead.
3. **Keep every result under 10 KB**, and each description under 4,096 characters.
4. **No call blocks for long.** `task_status`'s 45 s wait is safe everywhere. The restart hold isn't. Progress notifications help on pi and Claude; agy's docs don't say whether they do there.
5. **Don't rely on tools being loaded.** T3 tells agents to try a tool's name once before calling it absent ([orchestrationInstructions.ts:54](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/packages/provider-core/src/server/orchestrationInstructions.ts#L54)). Useful in Stead's text.
6. **"Finished" means the Turn ended and no background work is left.** T3's `task_status` says that a finished turn with live child work isn't done ([tools.ts:108](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/apps/server/src/mcp/toolkits/orchestrator/tools.ts#L108-L110)).
7. **Wake with an ordinary message**, queued until the Turn ends. T3 does this for a child's question, and drops the wake if the question is answered first ([DelegatedTaskQuestionReactor.ts:35](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/apps/server/src/orchestration-v2/DelegatedTaskQuestionReactor.ts#L35-L87)). Recheck just before sending, because the harness may have started its own Turn.

### Suggested additions to the question model

Stead's current types are in [`request.rs`](https://github.com/soodoh/stead/blob/531b1ddbd0514c00c454f17570bfd792615c6794/crates/stead-harness/src/request.rs#L64-L112).

| Field | Needed by |
| --- | --- |
| `QuestionOption.preview` (Markdown, optional) | Claude |
| `Question.required` | ACP forms |
| `Question.default` (prefilled text or option) | pi `editor`, ACP defaults |
| `Question.min_selections` and `max_selections` | ACP multi-select |
| `QuestionAsked.blocking` (default true) | Codex async, ACP v2 while idle |
| `DismissQuestion.reason` (`skipped`, `replied_in_chat`, `dismissed`) | Claude; ACP `decline` and `cancel` |
| a way to leave one question of a set unanswered | Claude `skipped`, optional ACP fields |

Numbers can stay text if the adapter validates them. Secret questions (Codex `isSecret`) should be hidden on input and left out of the Thread log. Attachments can wait for L1, as every harness takes them as paths in the answer text.

## 9. What I couldn't verify

- What Claude does in plan mode with an MCP tool that has no `readOnlyHint`. The docs don't say, and T3's comment is the only source. One recorded fixture would settle it.
- How the raw Claude CLI wire turns on option previews.
- Whether a repeated `--append-system-prompt` keeps only the last value.
- Whether agy's appended text survives compaction and resume, and whether it has a size limit.
- Whether agy's 3-minute timeout applies to servers passed over ACP, and whether progress resets it.
- Which ACP agents accept an MCP server and never show its tools.
- The ACP modes of Cursor, Grok, Muse, fx and Copilot. Their notes come from T3's code, partly for a different protocol.
- Whether T3's version-specific workarounds are still needed on the newest releases.
