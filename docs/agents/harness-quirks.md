# Harness quirks

How each **Harness** really behaves where it affects Stead: instructions, MCP tools, questions, steering, and work that outlives a Turn. It covers behaviour only. What Stead does about it is in the specs, tickets and [ADRs](../adr/).

## How to use and update this page

- **Check before you rely on a line.** Harnesses change weekly, so compare the version given with the one you're driving.
- **Add a fact when you learn it**, with a mark and the version. Correct or delete a line that has stopped being true.
- **Leave out** anything about real sessions, accounts or credentials.

| Mark           | Meaning                                                           |
| -------------- | ----------------------------------------------------------------- |
| **[tested]**   | seen by running that version                                      |
| **[docs]**     | from the harness's own docs, source, changelog or schema          |
| **[T3]**       | known only from T3 Code's code or comments, so treat it as a lead |
| **[inferred]** | reasoned, not seen                                                |

Most lines come from [research on 2026-12-23](https://github.com/soodoh/stead/blob/research/harness-agent-quirks/research/428-harness-agent-quirks.md), which links the exact source of each. It read Claude Code's docs at 2.1.353, pi at 1.10.0, agy at 1.6.2, and T3 Code at `9c40f39`.

## Every harness

- An idle session accepts an ordinary message and starts a Turn. Nothing harness-specific is needed to wake it. **[docs]**
- Background work ends with the harness's process at the latest. **[inferred]**; **[tested]** for a Claude command, 2.1.353
- None has a native attachment on the answer to a question. A path in the text works. **[docs]**
- Set every MCP annotation explicitly. Codex treats a missing hint as destructive. **[docs]**

|                        | Claude                                             | pi                             | agy                                    |
| ---------------------- | -------------------------------------------------- | ------------------------------ | -------------------------------------- |
| MCP tools by default   | deferred, name only                                | callable only from scripts     | lazy, name only                        |
| To load a tool upfront | `_meta["anthropic/alwaysLoad"]`                    | `exposure: "direct"`           | `_meta["antigravity/alwaysLoad"]`      |
| Tool result limit      | 25,000 tokens or 50,000 characters, then a file    | 20 KB, with the middle cut out | 10 KB for on-demand tools, then a file |
| Tool call timeout      | about 28 h, or 30 min with no response or progress | 60 s, reset by progress        | 3 min                                  |

All of these are **[docs]**.

## Claude

### Instructions

- A second `--append-system-prompt` silently replaces the first. The inline and `-file` forms combine. **[tested]** 2.1.353
- A resumed or forked session keeps the system prompt of its first request, whatever the launch passes. **[tested]** 2.1.353
- With `--system-prompt-snapshot off`, it uses the launch's text instead, but only for launches that pass the flag. **[tested]** 2.1.353
- The appended text survives compaction. **[docs]** What a compaction records after a launch with the snapshot off is unknown.
- Claude's own Subagents don't get the appended text. **[T3]**

### Tools

- Plan mode refuses an MCP tool that isn't marked `readOnlyHint`, even with an allow rule. It denies a read-only one that has no allow rule. Both are needed. **[tested]** 2.1.353
- An upfront tool's description, and the server's instructions, are cut at 4,096 characters. **[docs]**
- Read-only tools may run in parallel. **[docs]**
- Newer models return longer text between tool calls only as a summary, so the client never gets the full text. **[docs]**

### Questions and approvals

- Questions arrive as `can_use_tool` requests for `AskUserQuestion`: 1 to 4 questions, each with 2 to 4 options. Subagents can't ask them. **[docs]**
- `AskUserQuestion` always takes a `preview` on an option, but only tells the model when to give one, and in which format, if `CLAUDE_CODE_QUESTION_PREVIEW_FORMAT` is `markdown` or `html`. Without it a model may still send one unprompted. With it, the tool tells the model that a multi-select question can't have previews. **[tested]** 2.1.348. The Agent SDK sets it from `toolConfig.askUserQuestion.previewFormat`. **[docs]** SDK 0.3.348
- An unanswered question is `skipped`, `replied_in_chat` or `dismissed`, but only when the session lists `ask_user_question_unanswered_v1`. **[docs]**
- A background Subagent can ask for approval after its parent has replied, when no Turn is running. **[T3]**
- The message of a denied `can_use_tool` reads as an error from the tool, which Claude ignores as the user's wish, unless it is worded like Claude Code's own rejection ("The user doesn't want to proceed with this tool use…"). **[tested]** 2.1.348

### Permission modes, model and commands

- `set_permission_mode` refuses `auto` where settings turn it off, but a `setMode` to `auto` that comes with a plan's approval is accepted unchecked. **[tested]** 2.1.348
- `set_permission_mode` refuses `bypassPermissions` unless the launch passed `--allow-dangerously-skip-permissions`. With that flag, plan mode still asks. **[tested]** 2.1.348
- In plan mode, the suggestions of a `can_use_tool` request can still include a broader mode. Taking it ends plan mode without an approved plan. **[tested]** 2.1.348
- `apply_flag_settings` reports success for an effort it doesn't know, and ignores it. `get_settings` says what applies, next to all of the user's settings. **[tested]** 2.1.348
- Skills are listed among the commands. Only the `init` that starts a Turn names which ones are skills. **[tested]** 2.1.348

### Steering and background work

- `priority: "now"` with a `uuid` and `origin: {"kind": "human"}` moves a running command to the background, and Claude reads the message in the same Turn. Without the origin, it waits for the command and the Turn ends as aborted. **[tested]** 2.1.353, with a command but not a Subagent
- `priority: "next"` is read at the next tool boundary of the running Turn, as a message without a priority is. `later` waits for the next Turn. **[tested]** 2.1.348
- `command_lifecycle` names a sent message by its uuid: `queued`, then `started` once Claude takes it, then `completed` or `cancelled`. T3 also handles `discarded` and `refused` **[T3]**. A message read in the middle of a Turn is echoed before its `started`, and one that starts a Turn after it. **[tested]** 2.1.348
- After an interrupt, a message that was already read gets `cancelled` too. **[tested]** 2.1.348
- `cancel_async_message` withdraws one unread message, with a `cancelled` frame before the answer. `cancelled: false` doesn't always mean that the message was read: one withdrawn right after it was sent is still dropped, with the `cancelled` frame after the answer. **[tested]** 2.1.348
- Unread messages that start a Turn together are joined: each is echoed under its own uuid, but the last echo holds the text of them all. **[tested]** 2.1.348
- `background_tasks_changed` carries the full list of running work. **[tested]** 2.1.353
- An interrupt leaves background commands running. `/clear` leaves them running inside the new session. **[tested]** 2.1.353
- When a background task ends, Claude starts a Turn by itself, whose `result` has `origin.kind: "task-notification"`. **[tested]** 2.1.353
- Several tasks that finish together give several results, some empty with `num_turns: 0`. **[docs]**
- A scheduled wake-up is in no list of running work, only in its own tool result. **[T3]**
- Unattended sessions stop background commands after 30 minutes, or up to 2 hours if the agent asks. **[docs]**

### Stored transcripts

"Read in" a version means read in that published release's code, not run.

- A rewind deletes nothing. What comes next gets the record that was rewound to as its parent, or none, so it is a sibling of what was taken back. It can be a caveat or an attachment ahead of the prompt. **[docs]** read in 2.1.100
- "Summarize from here" writes a `compact_boundary` whose `logicalParentUuid` is the last message before the chosen one. It looks like a rewind but takes nothing back. **[docs]** read in 2.1.100
- Resuming after Claude died during a tool call drops the call, and the next prompt follows the message before it. **[docs]** read in 2.1.100
- Older versions wrote no `compact_boundary`. A compacted conversation starts with its `isCompactSummary` record, which has no parent. **[docs]** read in 1.0.60; 1.0.110 has the boundary
- No record ends a Turn. **[tested]** 2.1.348
- `/goal` stores its "Goal set" output, then an `isMeta` record ("A session-scoped Stop hook is now active…") that sets Claude to work in the same Turn. **[tested]** 2.1.353
- A message sent while Claude works is stored under a new uuid. The one it was sent with is in `attachment.source_uuid`. **[tested]** 2.1.348
- Messages joined for the next Turn are stored as one record with the last one's uuid. `mergedSendUuids` lists the others. Their blocks follow each other. When a message but the last ends in text, that text gets a newline, and when it ends in an image, nothing marks its end. If all were plain strings, so is the joined text. **[tested]** 2.1.353
- `/branch` copies the records with their uuids and adds `forkedFrom`. **[docs]** read in 2.1.100. `--fork-session` records no origin. **[tested]** 2.1.348
- Older versions kept a Subagent's records in the session's own transcript, as a chain with `isSidechain: true` and no first parent. **[docs]** read in 1.0.60 and 2.0.0
- Later ones gave it a transcript of its own, first without `.meta.json` (2.0.58 to 2.1.62), then with one that lacks `toolUseId` (2.1.100, 2.1.121). The call's result names the Subagent in `toolUseResult.agentId`, unless the call failed. **[docs]** read in those releases; 2.1.200 has `toolUseId`
- The `<task-notification>` of a background Subagent had no `<tool-use-id>` at first. Its `<task-id>` is the Subagent's id. **[docs]** read in 2.1.30 and 2.1.45; 2.1.47 has the call
- Before `<task-notification>`, a background Subagent's end was an `<agent-notification>` with its id in `<agent-id>` (2.0.60 to 2.0.76), and a command's a `<bash-notification>` with `<shell-id>` (2.0.62 to 2.0.76). In 2.0.68 to 2.0.76, `<task-notification>` was for remote tasks only. **[docs]** read in 2.0.58 to 2.0.76 and 2.1.0
- Up to 2.1.10, the TUI joined everything that had queued up during a Turn into one user record, with newlines: notifications, and what the user had typed. 2.1.15 sends one at a time. **[docs]** read in 2.0.60, 2.0.76, 2.1.10 and 2.1.15
- A stored notification had no `origin`, so it looks like the user's message. A line that starts with "Read the output file to retrieve the result: " or "Full transcript available at: " can follow it. **[docs]** read in 2.1.0 to 2.1.80; 2.1.90 has the `origin`
- The end of a background Subagent can also be an attachment: `async_agent_status` with `agentId` (2.0.28 to 2.0.64), then `task_status` with the id in `taskId`, whose `status` can also be `running`. Up to 2.0.58, there is nothing else. **[docs]** read in 2.0.28 to 2.1.100
- Older versions stored a `#` line as `<user-memory-input>`, followed by a `(no content)` record in 1.0.60, and an `&` line as `<background-task-input>`, followed by a `<background-task-output>`. Neither makes Claude reply. **[docs]** read in 1.0.60, 2.0.58 and 2.1.45

## pi

- **Instructions:** add a section through `systemPromptOptions.sections` in `before_agent_start`. Returning `systemPrompt` replaces the whole prompt. A section survives compaction. **[docs]**
- **Tools:** the first prompt waits up to 10 s for MCP servers, but only for `direct` ones. **[docs]**
- **Tools:** a server named `stead` in the user's `mcp.json` wins over the extension's, and `--no-mcp` removes both. **[docs]**
- **Questions:** pi has no question tool. Extensions can open four blocking dialogs: `select`, `confirm`, `input` and `editor`. A `select` option is a plain string. **[docs]**
- **Questions:** a dialog can have a timeout, after which pi answers it itself. **[docs]**
- **Turns:** wait for `agent_settled`. Retries, compaction and queued messages can follow `agent_end`. **[docs]**
- **Turns:** an extension can start one on an idle session, so an `agent_start` may have no prompt. **[docs]**
- **Steering:** pi handles RPC lines concurrently, so `clear_queue` or `abort` overtakes a prompt it hasn't acknowledged. **[tested]** 1.10.0
- **Steering:** an `abort` while a tool runs adds the next queued steer to the session, and pi stops without answering it. A prompt sent before `agent_settled` ends up the same way. **[tested]** 1.10.0
- **Steering:** pi queues steers while it still prepares a prompt, such as by compacting the context, and answers that prompt only once it is prepared. An `abort` meanwhile is carried out when the run starts, after pi has taken a queued steer. **[tested]** 1.10.0. One that arrives before the preparation, such as during an extension's `input` handler, is forgotten. **[docs]** 1.10.0
- **Steering:** pi answers a `prompt` that is an extension's command only once the handler returns. One that calls `ctx.waitForIdle()` is answered after the Turn. **[tested]** 1.10.0
- **Steering:** pi takes steers when a run starts and right after `turn_end`, and announces them one by one before the model's `message_start`. In between, `clear_queue` returns the ones it hasn't announced although the model still gets them. **[tested]** 1.10.0 with a compaction and with an image to resize, **[docs]** for an extension's slow `turn_start` or `message_start` handler
- **Steering:** when a steer is queued after `agent_end`, such as during a compaction, pi goes on by itself and takes it before it writes `agent_start`. An extension's slow `agent_start` handler delays that line, and until then `clear_queue` returns messages that the model still gets. Nothing on the wire shows it. **[docs]** 1.10.0
- **Steering:** with `steeringMode: "all"` in the user's settings, pi takes every steer at once rather than one per step. **[tested]** 1.10.0
- **Steering:** after a failed response, pi takes no steer until it tries again. **[docs]** 1.10.0
- **Steering:** when pi resizes an image, it adds a note to the message's text, so the text no longer equals what was sent. **[tested]** 1.10.0
- **Steering:** `clear_queue` returns only text, and drops an extension's queued custom messages (`pi.sendMessage`) without returning them. **[docs]** 1.10.0
- **Compaction:** pi refuses a prompt while it compacts. Keep the message and send it again. **[T3]** 1.4.0

## Copilot

Seen in the session files of Copilot CLI 1.0.129, with a scripted model. The scripted `cargo xtask record-harness copilot` scenarios record the offline run, the queued message, the cut-off reply and the `subagentStop` hook again. The rest came from one-off runs.

- **Offline:** `COPILOT_OFFLINE=true` with `COPILOT_PROVIDER_BASE_URL` needs no login. A session of the `--headless` server ignores the latter and takes its provider from `session.create`'s `inference`. **[tested]** 1.0.129
- **Turns:** `assistant.turn_start` and `turn_end` frame one call of the model. `turnId` counts them from `"0"` for each message, and from `"0"` again when Copilot wakes the agent for finished background work, after a `system.notification`. **[tested]** 1.0.129
- **Turns:** after a reply that the output limit cuts off, Copilot calls the model again with the next `turnId`, and logs no `user.message` for its request to continue. A cut-off call of only reasoning logs no `assistant.message`. After a few cut-offs in a row (three, in these runs) Copilot stops with no `session.error`, and the last call logs an `assistant.message` even if it holds only reasoning. **[tested]** 1.0.129
- **Turns:** a reply of only reasoning that wasn't cut off ends the Turn. **[tested]** 1.0.129
- **Background work:** a background Subagent that has finished gets a second `subagent.completed`, with `cancelled: true`, when its session shuts down. **[tested]** 1.0.129
- **Steering:** a queued message is still delivered after a model call fails for good, with `delivery: "queued"`. So is one sent to steer that call (`mode: "immediate"`), whose reply's `originatingMessageId` then names the failed message. **[tested]** 1.0.129
- **Hooks:** an `agentStop` hook that blocks has its reason logged as a `user.message` with that `content` and `delivery: "queued"`. It doesn't run after a fatal `session.error`. **[tested]** 1.0.129
- **Hooks:** a `subagentStop` hook that blocks has its reason logged as a `user.message` of the Subagent with `source: "system"` and empty `content`; the reason is in `transformedContent`. Its `hook.start` and `hook.end` carry no `agentId`. **[tested]** 1.0.129

## agy (Antigravity)

agy speaks ACP v1 only.

- **Instructions:** agy advertises `_meta.antigravity.systemPrompt.append`, not ACP's standard field. **[tested]** 1.6.2. Whether the text survives compaction is unknown.
- **Instructions:** never write rules into `~/.gemini`. They would apply to every agy session. **[docs]**
- **Tools:** client MCP servers are lazy since 1.5.26. **[docs]**
- **Tools:** the 10 KB limit is on _results_ of on-demand tools, not on tool lists. **[docs]**
- **Tools:** models copy a display-only `toolSummary` into the arguments of MCP calls. Ignore it. **[T3]**
- **Questions:** they arrive as ACP forms. Question `qN` is paired with a text field `qN_other`, and keys are in lexical order, so `q10` comes before `q2`. **[T3]**
- **Questions:** some arrive as permission requests with fixed options. **[T3]** Subagents don't ask by default since 1.6.0. **[docs]**
- **Questions:** steering a Turn that had an open question once failed the Turn ([Agent loop](https://github.com/soodoh/stead/issues/28)).
- **Steering:** a second prompt steers. agy never says that it read one ([Harness support](https://github.com/soodoh/stead/issues/442)).
- **Background work:** since 1.5.15, the prompt stays open while non-daemon work runs. A daemon task, such as a dev server, lets the Turn end. **[docs]**
- **Background work:** agy can wake with no prompt open. **[docs]** No prompt response ends that Turn, so T3 ends it at the next `usage_update`. **[T3]**
- **Background work:** cancelling a prompt also stops its Subagents and background tasks. **[docs]**
- **Background work:** agy sometimes loses the wake for a finished command. T3 gives up after 30 minutes. **[T3]**

## opencode

- **Sessions:** 2.x's import of a 1.x step keeps `finish`, adds no `error`, keeps a failed call's message and end time, sets the step's `time.completed` from when its row was last written, and writes no `idle` rows. **[docs]** 2.6.7
- **Sessions:** 2.x's import makes a 1.x user message of only synthetic text a `synthetic` row with the same id and creation time, and gives one that has other text too a `user` row with a `synthetic` row after it. It keeps 1.x's tables and writes them no more, so what 2.x makes itself, a fork's copies among them, has no row there. **[docs]** 2.6.7
- **Sessions:** a 1.x fork writes the messages it copies as new rows. They keep the original's creation and completion times, but each row's `time_updated` is when it forked. **[docs]** 1.19.6
- **Sessions:** 2.x fails a step that it stops for a declined permission or a dismissed question with an `aborted` error. A declined call's error is "The user declined this tool call", but a dismissed question keeps 1.x's words. **[docs]** 2.6.7
- **Permissions:** 1.x's `opencode run` without `--auto` rejects every permission request. **[tested]** 1.19.6
- **Background work:** 1.x's `task` tool runs in the background only with `OPENCODE_EXPERIMENTAL_BACKGROUND_SUBAGENTS=true`. **[docs]** 1.19.6
- **Background work:** 1.x's `opencode run` exits once its session is idle, even with a background Subagent still to report. A run attached to `opencode serve` leaves it running. **[docs]** 1.19.6 for the exit, **[tested]** for the server
- **Background work:** in 1.x, a background Subagent's report is a user message of synthetic text that begins `<task id=`, and it starts a new Turn in an idle session. **[tested]** 1.19.6
- **Background work:** in 1.x, a report that arrives during a step is answered by a later step of the same Turn, unless that step stops opencode. **[docs]** 1.19.6
- **Background work:** in 1.x, a prompt sent during a run joins that run. If a step stops opencode first, nothing answers the prompt, and a later report starts a new run. **[docs]** 1.19.6
- **Background work:** 2.x words its own background reports as `synthetic` rows that begin `<background-result`, not `<task id=`. **[docs]** 2.6.7
- **Subagents:** in 1.x, a rejected call in a foreground Subagent fails the parent's `task` call, and the parent goes on. A `task` call that opencode was killed in stays `running` for good. **[tested]** 1.19.6

## Generic ACP

- **Instructions:** `systemPrompt: {mode: "append", …}` is standard, but allowed only where the agent advertises `sessionCapabilities.systemPrompt`. `claude-agent-acp` and `codex-acp` do. OpenCode and Gemini CLI don't. **[docs]**
- **Instructions:** text put in a prompt is lost at compaction, and stops a leading slash command from running. **[T3]**
- **Tools:** agents must accept stdio MCP servers, but Copilot CLI 1.0.105 rejects them, and some agents accept a server and never show its tools. **[T3]**
- **Questions:** an agent may send a form only if the client advertises `elicitation: {"form": {}}`. An empty `{}` means none. **[docs]**
- **Questions:** forms may never ask for secrets. **[docs]**
- **Turns:** v2 reports `running`, `idle` and a `background` list, and work can start with no prompt. v1 defines none of this, so output can arrive after the prompt's response. **[docs]**
- **Usage:** some older agents report totals for the whole session in `PromptResponse.usage`, which inflates each Turn's count. **[T3]**
- **Usage:** `claude-agent-acp` and `codex-acp` leave cached tokens out of `inputTokens`, though ACP's proposal counts them in. Schema 1.26 drops `PromptResponse.usage` for a `token_usage` update per model call. **[docs]**
- **Steering:** a v2 agent must take a prompt in any state, and either steers with it or holds it. Its answer only says that the message was added, and can come after the Turn's `idle`. **[docs]**
- **Interrupts:** in v2, `session/cancel` covers the prompts sent before it that weren't added yet, and refuses them with `-32800`. A v1 agent should answer `cancelled`, but ACP's docs warn that an aborted call can surface as an error. **[docs]**
- **Sessions:** in v2, a user message that the agent keeps has the same id after a resume. Other messages only should. **[docs]**
- **Tools:** the input of a `pending` tool call may still be streaming. **[docs]**

### Particular agents

- **Codex:** questions have no multi-select, and it can ask without blocking. `codex-acp` turns those into forms. **[docs]**
- **Codex:** in Code Mode, the model keeps polling a tool call that blocks. **[T3]**
- **Codex:** a Thread fails if the organisation's requirements forbid full access and the client asks for it. **[T3]**
- **fx:** the user's own MCP servers load only with `profileMcpServers: true`, and a second prompt steers only with `_meta: {fx: {steer: true}}`. **[T3]**
- **fx:** it doesn't forward its Subagents' permission prompts, so they stall in supervised mode. **[T3]**
- **Kiro:** the user's hooks load only if the client opts in, and a cancel sent just after a prompt can be ignored. **[T3]**
- **Cursor:** a team's MCP policy can block injected servers. Seen in its SDK, not in ACP. **[T3]**
