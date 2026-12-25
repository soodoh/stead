# Harness quirks

How each **Harness** really behaves where it affects Stead: instructions, MCP tools, questions, steering, and work that outlives a Turn. It covers behaviour only. What Stead does about it is in the specs, tickets and [ADRs](../adr/), and where each one's source is and how to record it is in [Harness sources](harness-sources.md).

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
- A background Subagent can ask for approval after its parent has replied, when no Turn is running. Neither the request nor its answer starts one. **[tested]** 2.1.348
- The message of a denied `can_use_tool` reads as an error from the tool, which Claude ignores as the user's wish, unless it is worded like Claude Code's own rejection ("The user doesn't want to proceed with this tool use…"). **[tested]** 2.1.348

### Usage, limits and sessions

- `result.usage` counts one Turn's tokens without its Subagents', except on `/compact` Turns and those interrupted while Claude streams its answer (`aborted_streaming`), where it is all zeros while `model_usage_since_last_result` has the counts. A Turn interrupted during a tool call (`aborted_tools`) has its counts. `modelUsage` and `total_cost_usd` include Subagents' tokens, and are running totals that `--resume` restores and `/clear` restarts. **[tested]** 2.1.348
- `init.model`, `modelUsage` and the `applied.model` of `get_settings` name a model with its variant, such as `claude-sonnet-4-6[1m]`, while `message_start` names only `claude-sonnet-4-6`. `modelUsage` lists each variant with its own `contextWindow`, but only once it has answered. After a switch during a Turn, the next request already goes to the new model, without another `init`. A request that Claude has already sent, its retries included, stays with the old one, even if `message_start` comes after `get_settings` names the new one. **[tested]** 2.1.353, against a fake API
- `system/status` with `status: "requesting"` comes before every request outside a Subagent. **[tested]** 2.1.348. A retry doesn't repeat it. **[tested]** 2.1.353, against a fake API
- Before it waits to retry a request that the API refused, such as with 529 `overloaded`, Claude writes `system/api_retry` with `attempt`, `max_retries`, `retry_delay_ms`, `error_status` and `error`. For the first request of a Turn, that comes after `init` and before the `user` replay. A retry of a Subagent's request writes none. **[tested]** 2.1.354, against a fake API. After a connection error, `error_status` is `null`. **[docs]** 2.1.348
- When the API answers an alias such as `claude-haiku-4-5` with a dated name (`claude-haiku-4-5-20251001`), `message_start` has the dated name, while `init.model` and `modelUsage` keep the alias. **[tested]** 2.1.353, against a fake API
- `get_usage` gives the total so far in `session.total_cost_usd`. **[tested]** 2.1.348 Without `skip_behaviors`, a later message waits for its answer. **[docs]** 2.1.348
- `rate_limit_event` comes when the account's state changes, so a second refused Turn gets none. The `assistant` message of every refused request has `api_error: "usage_limit_reached"` and `api_error_params.rate_limit_info`. **[tested]** 2.1.348, against a fake API
- `autoContinueAtUsageLimit`, on by default in interactive sessions, waits for a usage limit to reset and goes on. **[docs]** 2.1.348. `apply_flag_settings` turns it off. **[tested]** 2.1.348
- In print mode, an `@path` anywhere in the prompt reads that file into it, even with no tools, unless `CLAUDE_CODE_DISABLE_FILE_MENTIONS` is set. A prompt that starts with `/` is a command, even with `--disable-slash-commands`. **[tested]** 2.1.348
- `--output-format json` reports an API error as `subtype: "success"` with `is_error: true`, and the error as `result`. **[tested]** 2.1.348
- After `/clear`, the new session's id is on the next `init`. `conversation_reset.new_conversation_id` is another id. **[tested]** 2.1.348

### Subagents and todos

- A Subagent's text is forwarded only with `--forward-subagent-text`, as whole messages rather than a stream. **[tested]** 2.1.348
- `SendMessage` to a finished Subagent sends a `task_started` that names the `SendMessage` call, while the Subagent's messages still name the first call as their parent. Both carry its task id. **[tested]** 2.1.348
- Subagents share the session's task list. **[tested]** 2.1.348 The task list survives `--resume`. **[docs]** The task tools don't repeat the whole list except on `TaskList` (in `tool_use_result.tasks`). **[tested]** 2.1.348
- Task ids are never used twice, so deleted tasks leave gaps in them, also after `--resume`. A task that a `TaskCreated` hook refuses uses up its id too: its `TaskCreate` fails with "TaskCreated hook feedback:". So does one whose hook the user interrupts, which looks like any other interrupted call. A `TaskCreate` with invalid input, or one that a `PreToolUse` hook refuses, uses none. **[tested]** 2.1.353, against a fake API
- A foreground Subagent's tool results have no `tool_use_result`; a backgrounded Subagent's completed result and a stopped Subagent's rejected result do. **[tested]** 2.1.348
- A `task_notification` without a report, such as a stopped Subagent's, has the task's description as its `summary`. **[tested]** 2.1.348
- `TaskUpdate` of a missing task is no error: its result says "Task not found", without `is_error`. **[tested]** 2.1.348
- Print mode on Haiku offers no todo tool unless `CLAUDE_CODE_ENABLE_TODO_TOOLS=1`, which gives the task tools, or `TodoWrite` with `CLAUDE_CODE_ENABLE_TASKS=0`. **[tested]** 2.1.348

### Permission modes, model and commands

- Launch flags `--model <model>` and `--effort <level>` set the session's model and effort level. **[tested]** 2.1.353 (`claude --help` and launch without login)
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
- `background_tasks_changed` carries the full list of running work. **[tested]** 2.1.353 and 2.1.348. It holds a Subagent's own work too (with a `parent_task_id`). Each entry has a `start_time` in milliseconds, which the SDK's types don't name. **[tested]** 2.1.348. Nothing is sent when a process starts. **[docs]** SDK 0.3.348
- The list names a monitor's task `local_bash`, like a command. The `task_started` that follows names the call, and so the tool. **[tested]** 2.1.348. The `monitor_mcp` and `monitor_ws` types appear only as strings in that release's binary. **[docs]** 2.1.348
- An interrupt leaves background commands running. **[tested]** 2.1.353 and 2.1.348. It kills background Subagents, during a Turn or between Turns, and starts no Turn for them (delivering their notification with the next message). With `perTaskStopAffordance: true` in `initialize`, it leaves Subagents running too. **[tested]** 2.1.348
- An interrupt writes the `task_notification` of each Subagent it kills, and the list without them, before its `control_response`: between Turns, during a Turn and before a Turn's first answer. **[tested]** 2.1.348, against a fake API
- `/clear` leaves background commands running inside the new session, and repeats the list. **[tested]** 2.1.353 and 2.1.348
- When Background work ends, Claude starts a Turn by itself, whose `result` has `origin.kind: "task-notification"`. **[tested]** 2.1.353 and 2.1.348. It has the `run_id` of the task as `origin.runId`. An event of a monitor that goes on starts one too, without a `runId`. **[tested]** 2.1.348
- Before a Turn's `result`, only what comes first tells why it started. The `init` of one that takes messages has `user_message_uuids`. A scheduled wake-up (`ScheduleWakeup`, `CronCreate`) has a `command_lifecycle` with `state: "started"` and a `wakeup_source` before its `init`, and no `origin`. Finished work has had its `task_notification`. **[tested]** 2.1.348
- When a task ends during a Turn, Claude can tell the model there: a replayed `user` message has `origin.kind: "task-notification"` and the `runId`. That task starts no Turn of its own. **[tested]** 2.1.348
- When tasks finish while Claude starts the Turn for the first of them, the next Turn is for all the others together. Each of them has a `result`, all but the last empty: `num_turns: 0`, right after an `init`. **[tested]** 2.1.348
- `stop_task` for a command or monitor starts no Turn: Claude tells the model with the next message. For a Subagent it starts one. **[tested]** 2.1.348. So does the model's own `TaskStop`: none for a command, one for a Subagent. **[tested]** 2.1.348, against a fake API
- The end of a Subagent's own background command goes to the Subagent (`owned_by_subagent: true`) and starts no Turn. **[tested]** 2.1.348
- A scheduled wake-up is in no list of running work, only in its own tool result. **[tested]** 2.1.348
- The `command_lifecycle` of a scheduled wake-up says `completed` after the `result` of its Turn. **[tested]** 2.1.348, against a fake API
- Unattended sessions stop background commands after 30 minutes, or up to 2 hours if the agent asks. **[docs]**

### Stored transcripts

"Read in" a version means read in that published release's code, not run.

- A rewind deletes nothing. What comes next gets the record that was rewound to as its parent, or none, so it is a sibling of what was taken back. It can be a caveat or an attachment ahead of the prompt. **[docs]** read in 2.1.100
- `--resume <id> --resume-session-at <uuid>` accepts any chain record's `uuid` (assistant, user, or tool result) and cuts the loaded history after that record. It writes nothing to the transcript until a prompt starts a Turn: the new prompt is not yet on disk at `system/init`, is on disk with `parentUuid: <uuid>` by the time its `user` echo arrives, and an unknown `<uuid>` exits 1 with an `error_during_execution` `result` (`num_turns: 0`) naming the missing uuid. **[tested]** 2.1.348 and 2.1.353, against a fake API
- The `rewind_conversation` control request takes `target_message_uuid` naming a user message and rewinds to before it, refusing assistant uuids with `reason: "target_not_found"`. **[tested]** 2.1.348 and 2.1.353, against a fake API
- "Summarize from here" writes a `compact_boundary` whose `logicalParentUuid` is the last message before the chosen one. It looks like a rewind but takes nothing back. **[docs]** read in 2.1.100
- Resuming after Claude died during a tool call drops the call, and the next prompt follows the message before it. **[docs]** read in 2.1.100
- Older versions wrote no `compact_boundary`. A compacted conversation starts with its `isCompactSummary` record, which has no parent. **[docs]** read in 1.0.60; 1.0.110 has the boundary
- No record ends a Turn. **[tested]** 2.1.348
- A Turn that Claude starts for finished Background work follows the notification's record: a `user` record with `origin.kind: "task-notification"`, or a `queued_command` attachment when it arrived during the Turn before. A scheduled wake-up's prompt is a `user` record with `isMeta: true`, `promptSource: "system"` and no `origin`. **[tested]** 2.1.353, against a fake API
- `/goal` stores its "Goal set" output, then an `isMeta` record ("A session-scoped Stop hook is now active…") that sets Claude to work in the same Turn. **[tested]** 2.1.353
- A message sent while Claude works is stored under a new uuid. The one it was sent with is in `attachment.source_uuid`. **[tested]** 2.1.348
- Messages joined for the next Turn are stored as one record with the last one's uuid. `mergedSendUuids` lists the others. Their blocks follow each other. When a message but the last ends in text, that text gets a newline, and when it ends in an image, nothing marks its end. If all were plain strings, so is the joined text. **[tested]** 2.1.353
- `/branch` copies the records with their uuids and adds `forkedFrom`. **[docs]** read in 2.1.100. `--fork-session` records no origin. **[tested]** 2.1.348
- `--resume <id> --fork-session [--resume-session-at <uuid>] [--session-id <new>]` writes no transcript file for the forked session until the first prompt starts a Turn (the file exists by `system/init`). In 2.1.348, 2.1.353 and 2.1.354 it copies the kept records with their original `uuid`s and no `forkedFrom`, whereas the Agent SDK's `forkSession` remaps every copied `uuid` and writes `forkedFrom: {sessionId, messageUuid}`. **[tested]** 2.1.348, 2.1.353 and 2.1.354, against a fake API; **[docs]** SDK 0.3.348 (`sdk.mjs`)
- `--fork-session` copies the whole history into the new file when `--resume-session-at` is omitted. 2.1.74 to 2.1.270 put their own `version` on the copies, so a record can be older than its version says. **[docs]** read in 2.1.72 to 2.1.270 and 2.1.300. Older and newer ones keep the version: **[docs]** read in 2.1.72 and 2.1.300, **[tested]** 2.1.353, against a fake API
- A `queued_command` attachment names what it holds in `commandMode`: `prompt` for the user's message or `task-notification`. **[docs]** read in 2.1.51 to 2.1.250; 2.1.50, which no longer joins notifications with typed text, has no `commandMode`. A message queued over the SDK has the mode `prompt` and no `origin`. **[tested]** 2.1.348. A queued `!` line has the mode `bash`. **[docs]** read in 2.1.112
- Older versions kept a Subagent's records in the session's own transcript, as a chain with `isSidechain: true` and no first parent. **[docs]** read in 1.0.60 and 2.0.0
- Later ones gave it a transcript of its own, first without `.meta.json` (2.0.58 to 2.1.62), then with one that lacks `toolUseId` (2.1.100, 2.1.121). The call's result names the Subagent in `toolUseResult.agentId`, unless the call failed. **[docs]** read in those releases; 2.1.200 has `toolUseId`
- The `<task-notification>` of a background Subagent had no `<tool-use-id>` at first. Its `<task-id>` is the Subagent's id. **[docs]** read in 2.1.30 and 2.1.45; 2.1.47 has the call
- Before `<task-notification>`, a background Subagent's end was an `<agent-notification>` with its id in `<agent-id>` (2.0.60 to 2.0.76), and a command's a `<bash-notification>` with `<shell-id>` (2.0.62 to 2.0.76). In 2.0.68 to 2.0.76, `<task-notification>` was for remote tasks only. **[docs]** read in 2.0.58 to 2.0.76 and 2.1.0
- Up to 2.1.12, the TUI joined everything that had queued up during a Turn into one user record, with newlines: notifications, and what the user had typed. 2.1.14 sends one at a time. **[docs]** read in 2.0.60, 2.0.76, 2.1.10 to 2.1.12, 2.1.14 and 2.1.15
- A stored notification had no `origin` at first, so it looks like the user's message. The TUI's have one since 2.1.83, and those of a session driven over the SDK since 2.1.110. A line that starts with "Read the output file to retrieve the result: " or "Full transcript available at: " can follow it, or a text that starts with "Last output:", "The remote review produced the following findings:", "Remote review did not produce output" or "The remote Ultraplan session did not produce a plan". **[docs]** read in 2.1.0 to 2.1.112
- Some of what Claude Code tells Claude like a notification has no tag. When the user stops all background Subagents in the TUI, that text is all there is, and none of them gets a notification: `Background agent "A" was stopped by the user.` or `2 background agents were stopped by the user: "A", "B".`, with their descriptions. Up to 2.1.69 it says "killed". **[docs]** read in 2.1.53 to 2.1.330; 2.1.52 doesn't have it. 2.1.353 stores a notification with the status `killed` for each instead. **[tested]** against a fake API
- With a feature flag on, stopping them can park them instead: `1 background agent was interrupted by the user and parked: "A". Progress is preserved; resume an agent by sending it a message.` A sentence like `1 background task was stopped by the user: "B".` can follow it or stand alone. **[docs]** read in 2.1.310 and 2.1.330
- Two more texts without a tag could be stored without an `origin`: `Stop hook blocking error from command "…"` in a `<system-reminder>` (since 2.1.69), and `Ultraplan completed. Call ExitPlanMode now.` **[docs]** read in 2.1.69 to 2.1.100, and in 2.1.72 and 2.1.76
- A prompt that came over the SDK has no `origin`, but `promptSource: "sdk"`, whatever its text looks like. A slash command has neither. **[tested]** 2.1.353, against a fake API. In the TUI, a typed prompt has `promptSource: "typed"`. **[tested]** 2.1.353. A notification has `promptSource: "system"` and `origin.kind: "task-notification"`. **[tested]** 2.1.346 to 2.1.353. 2.1.160 stores neither `promptSource` nor an `origin` for a prompt, and 2.1.170 has `promptSource`. **[docs]** read in those releases. So before that, nothing tells a prompt that is only a pasted notification from a notification without an `origin`, which a Fork can hold a copy of. Nor does anything tell a copy of a record in which an old version joined the two from a question about a pasted notification
- The `<result>` and `<summary>` of a background Subagent's stored notification have `&`, `<` and `>` escaped as `&amp;`, `&lt;` and `&gt;`. The `task_notification` on the wire has the plain text. **[tested]** 2.1.353, against a fake API. Up to 2.1.89, they are stored as they are. **[docs]** read in 2.1.80 to 2.1.92, 2.1.100 and 2.1.112. In a Fork's copy of an older one, only a `<` or `>` in the text shows that it was never escaped
- The stored result of a stopped Subagent's call is an error. When the user stopped only the Subagent, it is `[Request interrupted by user for tool use]`, and the Turn goes on. **[tested]** 2.1.348. When the user interrupted the Turn, it is "The user doesn't want to proceed with this tool use…", also for each of several Subagents, and says further on that "this call was stopped while running, not refused before it ran". **[tested]** 2.1.347, 2.1.348 and 2.1.353, against a fake API and in stored sessions (string also present in 2.1.346). A Subagent that ran in the call of another one that Claude stopped gets "[Tool call not completed: your task was stopped…". **[inferred]** from 2.1.353's binary strings. The wire says `stopped` for the first two. **[tested]** 2.1.348 and 2.1.353
- An `Agent` call that was refused, or whose input is invalid, stores an error too, but starts no Subagent: no `task_started`, no transcript and no metadata. A refused one has the same text without "stopped while running". **[tested]** 2.1.348 and 2.1.353, against a fake API and in stored sessions
- `SendMessage` to a Subagent that has ended stores `resumedAgentId` in its `toolUseResult`, and the notification of the second run names the `SendMessage` call. The first run's notification can be stored after that `SendMessage` result (as a `queued_command` attachment). To one that still works, there is no `resumedAgentId`. If that one ends before it takes the message, it starts again by itself, and the notification of that run has a `<task-id>` but no `<tool-use-id>`. **[tested]** 2.1.353, against a fake API; 2.1.348 for `resumedAgentId`
- The results of a Subagent's own calls are stored without `toolUseResult`, except for rejected ones, so only their text tells that an `Agent` call went to the background or which Subagent a message resumed. **[tested]** 2.1.348 and 2.1.353
- The notification for a Subagent that another Subagent started in the background goes to the session's transcript when that one has ended. **[tested]** 2.1.353, against a fake API
- The result of a Subagent's call puts a frame around its report: notes, then a line that starts with `[Subagent hand-back]` and ends with "The report follows:", the report with two spaces before each line, and its id and usage. **[tested]** 2.1.346 to 2.1.353. The `summary` of the wire's `task_notification` is the report alone. **[tested]** 2.1.348 and 2.1.353
- The `<summary>` of a failed Subagent's stored notification is `Agent "A" failed: ` and the error, which the wire's `summary` has alone. **[tested]** 2.1.353, against a fake API
- `--fork-session` copies none of the Subagents' files. **[tested]** 2.1.353, against a fake API
- Every Subagent's metadata has `toolUseId`, except for a Workflow's agents. **[tested]** 2.1.346 to 2.1.353
- The output and the arguments of a slash command are stored without escaping. **[tested]** 2.1.353, against a fake API
- The end of a background Subagent can also be an attachment: `async_agent_status` with `agentId` (2.0.28 to 2.0.64), then `task_status` with the id in `taskId`, whose `status` can also be `running`. Up to 2.0.58, there is nothing else. **[docs]** read in 2.0.28 to 2.1.100
- Older versions stored a `#` line as `<user-memory-input>`, followed by a `(no content)` record in 1.0.60, and an `&` line as `<background-task-input>`, followed by a `<background-task-output>`. Neither makes Claude reply. **[docs]** read in 1.0.60, 2.0.58 and 2.1.45

## Codex

These are about the sessions it stores under `$CODEX_HOME`. Codex as an ACP agent is under [Particular agents](#particular-agents).

- **Sessions:** a revert starts a new rollout, `rollout-<time>-<session>_<rollout>.jsonl`, and leaves the old one as it is. It numbers its records from the cut, so the ordinals of what it discarded are used again, and it is dated from the revert, not from the session's start. A revert to before the session's first Turn doesn't name the old rollout at all. **[docs]** 0.180.0, `thread-store/src/local/revert_thread.rs` and `paginated_fork.rs`
- **Sessions:** the process that writes a session holds a lock on `thread-writer-locks/<session>.lock`. **[tested]** 0.180.0
- **Sessions:** `codex migrate-rollouts --apply` rewrites older rollouts with numbered records. A Subagent without a compaction gets a `subagent_history_start_ordinal` past its last record, so Codex and stead's reader show nothing of it. A fork of a Subagent gets no `history_base`, so stead's reader also shows what it copied from the Subagent's parent. **[docs]** 0.180.0, `thread-store/src/local/rollout_migration.rs`, `rollout_migration/canonicalizer.rs` and `publish.rs`
- **Turns:** Codex before 0.100 stores no start or end of a Turn, only `turn_aborted`. **[docs]** `core/src/rollout/policy.rs` at 0.98.0 and 0.100.0
- **Turns:** a `!` command in an idle session is stored with the start and end of a Turn. **[docs]** 0.180.0, `core/src/tasks/user_shell.rs`
- **Turns:** `thread_rolled_back.num_turns` counts the user's messages. Compactions and `!` commands after the last of them go with it. **[docs]** 0.110.0 and 0.180.0, `tui/src/app_backtrack.rs` and `core/src/context_manager/history.rs`
- **Turns:** the TUI counts only the prompts it shows. Core and app-server also count a `/review`, which leaves a `user` message for the model and no `user_message` event. **[docs]** 0.110.0, `core/src/tasks/review.rs` and `app-server-protocol/src/protocol/thread_history.rs`
- **Tools:** up to 0.140, a rollout by default says only in the output the model gets that a command failed. The part before `Output:` has a line `Process exited with code N` for `exec_command` and `Exit code: N` for `shell_command`. `shell` gives JSON with `metadata.exit_code`. A call that was rejected, aborted or never started gets a fixed text instead. **[docs]** 0.80.0, 0.110.0 and 0.140.0, `core/src/tools/` (`mod.rs`, `events.rs`, `parallel.rs`, `handlers/`) and `rollout/policy.rs`
- **Subagents:** an older Subagent's rollout starts with a copy of its parent's history, up to its own first Turn. **[tested]** 0.110.0
- **Subagents:** the reviewer of `/review` is a session with a `parent_thread_id`, but no record of the parent names it. **[docs]** 0.180.0, `core/src/codex_delegate.rs`
- **Subagents:** in multi-agent v2, a task is a `response_item` of type `agent_message` whose text starts with `Message Type: NEW_TASK`. Its payload is readable if the parent called the tool from Code Mode, or directly with an empty `encrypted_function_args`. Other direct calls encrypt it. **[docs]** 0.180.0, `protocol/src/protocol.rs`, `core/src/context/inter_agent_message.rs`, `core/src/tools/router.rs` and `core/src/tools/handlers/multi_agents_v2.rs`
- **Subagents:** older versions store a v2 task differently: 0.130 as an `assistant` message whose text is JSON with `author`, `recipient`, `content` and `trigger_turn`, and 0.140 as an `inter_agent_communication` record with those fields. **[docs]** 0.130.0 and 0.140.0, `protocol/src/protocol.rs` and `core/src/session/mod.rs`
- **Subagents:** a v2 Subagent's rollout can start with records copied from its parent. Its own start at `subagent_history_start_ordinal`, and Codex doesn't show the ones before. A fork of the Subagent continues that rollout without repeating the ordinal. **[docs]** 0.180.0, `core/src/agent/history.rs` and `thread-store/src/local/thread_history_materialization.rs`

## pi

- **Sessions:** pi creates its session file only once the session has a user or assistant message (`_hasConversation` and `_persist` in `dist/core/session-manager.js`), so launching `--session <id>` after a refused prompt or a handled command exits 1 with "No session found matching …" (`dist/main.js`). **[docs]** 1.10.0
- **Sessions:** launch flags `--model <pattern>` and `--thinking <level>` set the model and effort level (`off`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`). **[tested]** 1.10.0 (`pi --help`)
- **Instructions:** add a section through `systemPromptOptions.sections` in `before_agent_start`. Returning `systemPrompt` replaces the whole prompt. A section survives compaction. **[docs]**
- **Tools:** the first prompt waits up to 10 s for MCP servers, but only for `direct` ones. **[docs]**
- **Tools:** a server named `stead` in the user's `mcp.json` wins over the extension's, and `--no-mcp` removes both. **[docs]**
- **Tools:** of several extensions' tools with one name, pi takes the one of the first extension, whenever each registered its own. `--extension` flags come first, in their order, and installed extensions after them. If two have registered the same name by the time they have loaded, pi refuses to start ("Tool … conflicts with …"). From `session_start` on, it says nothing. **[tested]** 1.10.0
- **Tools:** a session remembers which tools were turned off in it. After a resume, another extension's tool with the name of one of those stays inactive too, until `setActiveTools` names it. Navigating the session tree brings back the tools that were active at the target, right before `session_tree`. **[tested]** 1.10.0
- **Tools:** with `codemode.mode: "only"`, a tool with `exposure: "direct"` isn't declared to the model. One with `"model-only"` is, and scripts can't call it. **[tested]** 1.10.0
- **Tools:** an extension learns the mode (`tui`, `rpc`, `json` or `print`) only with `session_start`, not while it loads. **[docs]** 1.10.0
- **Questions:** pi has no question tool. Extensions can open four blocking dialogs: `select`, `confirm`, `input` and `editor`. A `select` option is a plain string. **[docs]**
- **Questions:** a dialog can have a timeout, after which pi answers it itself. **[docs]**
- **Questions:** a dialog's request has its own id and nothing that names the prompt or Turn it is for. **[docs]** 1.10.0
- **Questions:** a dialog that gets the tool's `signal` closes when the agent is aborted. Nothing on the wire says so until the tool call ends. **[docs]** 1.10.0
- **Turns:** wait for `agent_settled`. Retries, compaction and queued messages can follow `agent_end`. **[docs]**
- **Turns:** a retry follows the `agent_end` of the failed response, with `auto_retry_start` (`attempt`, `maxAttempts`, `delayMs`, `errorMessage`) before the wait. `errorMessage` can be the API's whole answer, such as `503: {"message":"overloaded"}`. **[tested]** 1.10.0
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
- **Background work:** when the `--headless` server ends because its input closed, a background Subagent gets a `subagent.completed` with `cancelled: true`, even one that had already finished and so has one without it. `session.destroy` logged none, not even for a Subagent that was still running. **[tested]** 1.0.129
- **Background work:** a finished background Subagent that `write_agent` sends more work logs only records of its own, from a `user.message` with `turnId` `"0"`. It logs no new `subagent.started`, and no `subagent.completed` when that work finishes; work that fails logs `subagent.failed`. A cut-off reply in that work goes on with `turnId` `"1"`, as in a Turn. **[tested]** 1.0.129
- **Background work:** the parent gets a `system.notification` of kind `agent_idle` when a background Subagent goes idle, but none when it was waiting for it in `read_agent`. **[tested]** 1.0.129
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

- **Sessions:** 2.x's import of a 1.x step keeps `finish`, copies 1.x's own `error` (`MessageAbortedError` becomes type `aborted`, `APIError` becomes `provider.error`), keeps a failed call's message and end time, sets the step's `time.completed` from when its row was last written, and writes no `idle` rows. **[tested]** 2.6.7, except **[docs]** for `APIError` and the failed call: `packages/core/src/database/v1-migration.bun.ts`
- **Sessions:** 2.x's import drops a 1.x user message that holds a `subtask` part and no `compaction`, file, agent or text that isn't ignored, and every assistant step whose parent holds a `subtask` part and that calls `task`. So a command such as `/review` keeps only the synthetic "Summarize the task tool output above and continue with your task." message, and one interrupted by disposing of the instance while its Subagent ran keeps nothing. **[tested]** 2.6.7 for a message with only a `subtask` part, **[docs]** for the exceptions: `packages/core/src/database/v1-migration.bun.ts`
- **Sessions:** of a step's parts, 2.x's import puts only text, reasoning and tool calls in its `content`. Without `step-start`, only 1.x's rows tell a step that called only `bash` and was cut off from a `!command`. **[tested]** 2.6.7 for the stopped step, **[docs]** for the `!command`
- **Sessions:** 2.x's import makes a call that 1.x left pending or running a failed one with an error of type `tool.interrupted`, "Tool execution was interrupted before V2 migration", and no end time. **[docs]** 2.6.7 `packages/core/src/database/v1-migration.bun.ts`
- **Sessions:** 2.x's import takes 1.x's messages in the order of their creation times. It skips a message or part that it can't read. A compaction's request pairs with only the first `summary: true` assistant step whose `parentID` is that request; that paired step gets no row, and the request becomes a `compaction` row only if that step has a `time.completed` and no `error`. One stopped during a retry wait has both, so its request keeps a row with an empty summary. Every other summary step — a duplicate with the same request `parentID`, or one whose `parentID` is a prompt, synthetic `Continue`, or `<task id=` report — is imported as an ordinary `assistant` row. **[tested]** 2.6.7 for a paired summary step and one with a prompt `parentID`, **[docs]** for the rest: `packages/core/src/database/v1-migration.bun.ts`
- **Sessions:** 2.x's import ends a session that called tools which 2.x renamed, changed or removed since its last compaction, such as `bash`, with a `system` row that tells the model so. That row has an id of its own and the creation time of the row before it. **[tested]** 2.6.7 for `bash`, **[docs]** for the rest: `legacyToolNotice` in `packages/core/src/database/v1-migration.bun.ts`
- **Sessions:** 2.x's committed revert deletes the `session_message` rows from a message on and leaves 1.x's `message` and `part` rows, so a message that only 1.x's tables hold was not necessarily dropped by the import. **[docs]** 2.6.7 `packages/core/src/session/projector.ts`
- **Sessions:** 1.x and 2.x stage a revert only in a session that isn't running, and carry it out before they take the next prompt. 2.x's `/undo` starts it at the last prompt with text, which can be one that joined a running Turn. **[docs]** 1.19.6 `session/revert.ts`, 2.6.7 `packages/core/src/session/session.ts` and `packages/tui/src/routes/session/index.tsx`
- **Sessions:** 2.x's committed revert also deletes the `idle` row that ended the Turn it starts in, and no row records the revert. So in 2.x's own history, the steps left of that Turn and the next prompt look like a prompt that joined a running Turn. A gap in `seq` doesn't tell them apart, as events without a row take numbers too, and the `event` table stays empty. `time_busy` holds only the last run's start, and a run that goes on after a shutdown sets it again. **[docs]** 2.6.7 `bus.ts`, `session/projector.ts` and `session/execution.ts` under `packages/core/src/`
- **Sessions:** a 2.x run that calls no model, such as a manual compaction, adds no `user` or `assistant` row and still ends with an `idle` row. **[docs]** 2.6.7 `runner/llm.ts`, `execution.ts` and `message-updater.ts` under `packages/core/src/session/`
- **Sessions:** 2.x's import makes a 1.x user message of only synthetic text a `synthetic` row with the same id and creation time, and gives one that has other text too a `user` row with a `synthetic` row after it. It keeps 1.x's tables and writes them no more, so what 2.x makes itself, a fork's copies among them, has no row there. **[tested]** 2.6.7 for the first kind of message and for keeping the tables, **[docs]** for the rest
- **Sessions:** a 1.x fork writes the messages it copies as new rows. They keep the original's creation and completion times, but each row's `time_updated` is when it forked. **[docs]** 1.19.6
- **Sessions:** 2.x fails a step that it stops for a declined permission or a dismissed question with an `aborted` error. A declined call's error is "The user declined this tool call", but a dismissed question keeps 1.x's words. **[docs]** 2.6.7
- **Sessions:** a 1.x step stopped while it waits to retry a failed request is stored with `time.completed` and neither `finish` nor `error`. So is a compaction's summary step stopped during such a wait. Seen with `opencode serve` and a provider that answers 503. **[tested]** 1.19.6
- **Sessions:** a 1.x step that overflows the context is stored the same way. Its run goes on with a user message whose `compaction` part has `overflow: true`, then a summary step, then the earlier prompt again as a new user message. Seen with a provider that answers `context_length_exceeded`. **[tested]** 1.19.6
- **Sessions:** 1.x's shell tool reports a command's output by writing the running call's `part` row again, and each write sets the row's `time_updated`. So the row shows that opencode was still working then. Read from the source (`tool/shell.ts` and `session/tools.ts` under `packages/opencode/src/`, `packages/core/src/database/schema.sql.ts`), not recorded. **[docs]** 1.19.6
- **Sessions:** 1.x can write a step's rows long after its run: pruning, off unless `compaction.prune` is set, rewrites the parts of completed calls from before the last two prompts. `opencode import` dates the `message` and `part` rows it adds at the import, message by message in order, while `data` and the `message` row keep when each message was made. A fork writes its copies in order too. Read from the source (`prune` in `session/compaction.ts`, `cli/cmd/import.ts`, `fork` in `session/session.ts`), not recorded. **[docs]** 1.19.6
- **Sessions:** a 1.x stream that ends without a finish leaves a step of that shape too, and the run makes another step. Read from the source (`process` in `session/processor.ts`, `runLoop` in `session/prompt.ts`), not recorded. **[docs]** 1.19.6
- **Sessions:** a 1.x step of the model's starts with a `step-start` part, also one that called only `bash` and was stopped during a retry wait. A `!command` stores a step with the tool part alone. **[tested]** 1.19.6 for the stopped step, **[docs]** 1.19.6 (`shellImpl` in `session/prompt.ts`) for the command
- **Sessions:** a 1.x compaction is a user message with a `compaction` part, `auto: false` when the user asked for it, and a `summary: true` step whose `parentID` is the message the run took it on. It wrote its summary only if that step has a `finish` and no `error`. A step stopped while its answer streams has `MessageAbortedError` and no `finish`. **[tested]** 1.19.6 for the shapes, **[docs]** 1.19.6 (`completedCompactions` in `session/compaction.ts`) for what counts as written
- **Sessions:** 1.x starts an automatic compaction only after a step ends (never while it runs), or before a run's first step when the last finished step's tokens overflow the current model, such as after switching to a model with a smaller context. An answer whose tokens fill the context starts one too, and once its summary is written, the same run tells the model to continue and makes another step. After a step that overflowed the context, opencode does its own compaction and not one that the user asked for during the step, which it drops once its own summary is written. Read from the source (`process` in `session/processor.ts`, `runLoop` in `session/prompt.ts`, `latest` in `session/message-v2.ts`), not recorded. **[docs]** 1.19.6
- **Sessions:** a 1.x compaction that overflows the context itself ends its run with a summary step that has a `ContextOverflowError` and, unlike other failures, a `finish` (`"error"`). So 1.x never does it again, and the next prompt's run answers right away. Read from the source (`process` in `session/compaction.ts`, `latest` in `session/message-v2.ts`), not recorded. **[docs]** 1.19.6
- **Sessions:** a 1.x compaction that is stopped or fails ends its run, so a prompt or report sent while it ran is not answered by that run. Read from the source (an error makes `process` in `session/compaction.ts` return `stop`, which `runLoop` in `session/prompt.ts` breaks on), not recorded. **[docs]** 1.19.6
- **Sessions:** 1.x stores a `/compact` sent during a run at once, and the run takes it after its current step, with the request as the summary step's `parentID`, or a user message that came after the request. One sent during a tool call so ends the run without sending the call's result back, even if the compaction succeeds, and without answering a prompt sent before the compaction. It goes on only if another user message arrives while the compaction runs. One sent while a compaction of opencode's own runs mid-run is done after it, on the message that compaction added to go on, if it added one, and so ends the run there. Read from the source (the TUI's `session.compact` in `packages/tui/src/routes/session/index.tsx` and `summarize` in `packages/opencode/src/server/routes/instance/httpapi/handlers/session.ts`, neither of which waits for an idle session, `runLoop` in `session/prompt.ts`, `latest` in `session/message-v2.ts` and `process` in `session/compaction.ts`), not recorded. **[docs]** 1.19.6
- **Sessions:** 1.x keeps a compaction that wrote no summary, unless it overflowed the context itself, and does it again in the next prompt's run, with a summary step whose `parentID` is that prompt. After one that opencode started itself, the run then goes on to the prompt. If that one was for a context overflow and an earlier prompt came before the one that overflowed, the run first sends the latter again, as a new user message after the new prompt. **[tested]** 1.19.6 with a fake provider, for a compaction stopped in a retry wait or mid-stream, and for the prompt sent again only in a retry wait. **[docs]** 1.19.6 (`process` in `session/compaction.ts`) for the earlier prompt
- **Sessions:** after doing again a compaction that the user asked for, a 1.x run ends without answering the prompt, since it ends at a step whose `parentID` is the last user message and whose `finish` is neither `tool-calls` nor `unknown`. It goes on if it got any other user message meanwhile, such as one of only synthetic text, which the TUI's `/move` and `/warp` send. A compaction request made after the summary row is done next, and the run ends with that one. **[tested]** 1.19.6 with a fake provider, for a prompt left unanswered, **[docs]** 1.19.6 (`runLoop` in `session/prompt.ts`) for the rest
- **Sessions:** the compaction that a 1.x run does again is usually that of the latest request at or before the summary step's `parentID`, but not always. A request made before the last step with a `finish` is never done again. The first summary step for a request saves a `tail_start_id` on its `compaction` part, unless it keeps no tail: also if the step failed with an API error, but not if the user stopped it. 1.x then puts the last request that has one, with its summary step, before the message it names, leaves out what is older, and does the last request in that order. So after an automatic compaction that failed and a `/compact` that failed too, the next prompt's run does the automatic one again and goes on to the prompt, if the automatic request is in the tail. Read from the source (`filterCompacted` and `latest` in `session/message-v2.ts`, `process` in `session/compaction.ts`, `runLoop` in `session/prompt.ts`), not recorded. **[docs]** 1.19.6
- **Sessions:** 1.x saves a prompt sent while the model writes its answer, a subtask command among them, with its own creation time, and the run in progress goes on to it: the run ends only after an answer to the last user message. A step records its `finish` before its `time.completed`, and both before the next step is made. Read from the source (`prompt` and `runLoop` in `session/prompt.ts`, `ensureRunning` in `effect/runner.ts`, `session/processor.ts`), not recorded. **[docs]** 1.19.6
- **Commands:** 1.x stores a command that runs as a subtask, such as the built-in `/review`, as a user message whose only part has type `subtask`. The run that takes it makes a step that calls `task`, then adds a user message of synthetic text, "Summarize the task tool output above and continue with your task.", and goes on. **[tested]** 1.19.6 for a configured command with `subtask: true`, **[docs]** for the built-in one, which sets it too
- **Commands:** what an interrupt leaves of such a subtask depends on how it comes. Disposing of the instance leaves its step with `finish: "tool-calls"`, a `time.completed` and no `error`; only the `task` call fails, with "Cancelled", and nothing follows. `POST /session/{id}/abort` cancels the Subagent first, so the call fails with "Tool execution failed: Task cancelled", and the run adds the synthetic message and is stopped in the next step, which records a `MessageAbortedError`. Seen with `opencode serve` and a provider that never answers the Subagent. **[tested]** 1.19.6
- **Commands:** when a stream breaks off after a call of `bash`, 1.x stops the command and stores the call as `completed`, with "User aborted the command" in its output. The retry goes on in the same step. **[tested]** 1.19.6
- **Interrupts:** a 1.x server that has seen several interrupted sessions can use a whole core for about 70 seconds after another abort, and answers nothing meanwhile. Seen in four runs that made the same seven sessions in one server, and not with a server for each. The cause is unknown. **[tested]** 1.19.6
- **Permissions:** 1.x's `opencode run` without `--auto` rejects every permission request. **[tested]** 1.19.6
- **Background work:** 1.x's `task` tool runs in the background only with `OPENCODE_EXPERIMENTAL_BACKGROUND_SUBAGENTS=true`. **[docs]** 1.19.6
- **Background work:** 1.x's `opencode run` exits once its session is idle, even with a background Subagent still to report. A run attached to `opencode serve` leaves it running. **[docs]** 1.19.6 for the exit, **[tested]** for the server
- **Background work:** in 1.x, a background Subagent's report is a user message of synthetic text that begins `<task id=`, and it starts a new Turn in an idle session. **[tested]** 1.19.6
- **Background work:** 1.x keeps its background Subagents in memory only, and resumes no run after a restart. So nothing reports for one that opencode died with, and only a new message or a compaction goes on with the session. **[docs]** 1.19.6 `packages/core/src/background-job.ts`, and the callers of `SessionPrompt.loop`
- **Background work:** in 1.x, a report that arrives during a step is answered by a later step of the same Turn, unless that step stops opencode. **[docs]** 1.19.6
- **Background work:** 1.x frees its runner before an aborted step records `time.completed`, so a report or prompt that arrives meanwhile starts a new run and is dated before the step's end. Read from the source (`Runner.cancel` in `effect/runner.ts`, `cleanup` in `session/processor.ts`), not recorded. **[docs]** 1.19.6
- **Background work:** 1.x ends its run after a step with an error, even with `experimental.continue_loop_on_deny`. It dates a prompt or report before it saves it and joins or starts a run, so one dated before a failed step ended can start the next run. Read from the source (`process` in `session/processor.ts`, `createUserMessage` and `runLoop` in `session/prompt.ts`), not recorded. **[docs]** 1.19.6
- **Background work:** in 1.x, a prompt sent during a run joins that run. If a step stops opencode first, nothing answers the prompt, and a later report starts a new run. **[docs]** 1.19.6
- **Background work:** 2.x words its own background reports as `synthetic` rows that begin `<background-result`, not `<task id=`. **[docs]** 2.6.7
- **Subagents:** in 1.x, a rejected call in a foreground Subagent fails the parent's `task` call, and the parent goes on. A `task` call that opencode was killed in stays `running` for good. **[tested]** 1.19.6
- **Subagents:** a 1.x `task` call writes the parent's `part` row when it starts the Subagent, not while the Subagent works (`packages/opencode/src/tool/task.ts`, `ctx.metadata`). **[docs]** 1.19.6. In the recorded 1.19.6 fixtures (`session`, `killed`, `background`, `rejected-subagent`, `command-disposed`, `command-aborted`), `state.time.start` precedes the child's user message, whose text matches `state.input.prompt`, and `msg_0002` in `killed.jsonl` is 5 ms after the call's `time_updated`. **[tested]** 1.19.6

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
- **Rewind and Fork:** nothing in `initialize` offers a rewind. An agent offers it on each cursor it announces, so only later. Schema 1.25 has cursors and `session/rewind` in v1 and v2, both only for a client that asks for them, but the newer [rewind RFD](https://agentclientprotocol.com/rfds/session-rewind) takes the rewind out of v1. Message ids are optional in v1 and can change on every load, while v2 keeps those of user messages. **[docs]**
- **Rewind and Fork:** `claude-agent-acp` and `codex-acp` announce most cursors `before` a user message, not `after` the message to keep. A resume without a replay announces none for the earlier conversation. **[docs]** claude-agent-acp 0.117.0, codex-acp 2.13.0
- **Modes:** mode ids aren't standard. `ask` means "ask for permission" in ACP's own example, but a mode without edits in some agents, such as Cursor. **[docs]** v1 for the first, **[inferred]** for Cursor.
- **Approvals:** in v2, the agent withdraws the requests of the work it stops with `$/cancel_request`. In v1 the client must cancel those of the session it cancels by itself, but not those of its child sessions until each reports `cancelled`. **[docs]** schema 1.25
- **Subagents:** announcing a child session doesn't say that it works, and what it started can still report something after it is idle. Its state tells. **[docs]** schema 1.25

### Particular agents

- **Codex:** questions have no multi-select, and it can ask without blocking. `codex-acp` turns those into forms. **[docs]**
- **Codex:** in Code Mode, the model keeps polling a tool call that blocks. **[T3]**
- **Codex:** a Thread fails if the organisation's requirements forbid full access and the client asks for it. **[T3]**
- **fx:** the user's own MCP servers load only with `profileMcpServers: true`, and a second prompt steers only with `_meta: {fx: {steer: true}}`. **[T3]**
- **fx:** it doesn't forward its Subagents' permission prompts, so they stall in supervised mode. **[T3]**
- **Kiro:** the user's hooks load only if the client opts in, and a cancel sent just after a prompt can be ignored. **[T3]**
- **Cursor:** a team's MCP policy can block injected servers. Seen in its SDK, not in ACP. **[T3]**
