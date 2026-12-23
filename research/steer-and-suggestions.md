# Withdrawing a steer, suggested replies and one-shot titles

Gathered 2026-12-23 for [soodoh/stead#442](https://github.com/soodoh/stead/issues/442), part of [Map: TUI conversation parity with T3](https://github.com/soodoh/stead/issues/440).

**How far to trust it.** Each fact is marked:

- **[Ran]**: seen in a short live session on this machine.
- **[Read]**: from the harness's own docs, types, source or schema.
- **[T3]**: known only from T3 Code's code, so treat it as a lead.
- **[Inferred]**: my conclusion.

| Harness          | What was run                                                                               | Model                |
| ---------------- | ------------------------------------------------------------------------------------------ | -------------------- |
| Claude Code      | 2.1.353, plus one edit and one suggestion session on 2.1.348                               | Haiku 5.5            |
| pi               | 1.10.0, with an empty config. pi isn't signed in here, so a local scripted server answered | none                 |
| agy              | 1.6.2 over ACP, and one `-p` run                                                           | Gemini Hydrogen, low |
| Other ACP agents | nothing                                                                                    |                      |

## 1. Short answer

- **Claude can do all of it.** It names each message as it's queued, read or withdrawn, withdraws one message by id, and says truthfully whether it managed to.
- **pi can do it with care.** It reports the read, but `clear_queue` takes back everything, so the others must be sent again. That works in order, without loss or duplicates, only if Steady waits for pi to acknowledge each step.
- **agy can steer, but not withdraw, and never says when it read the message.** The _sent, waiting to be read_ state has to end on a guess.
- **ACP v2 reports the read** by answering the prompt. Withdrawing one is best effort. **ACP v1 has neither.**
- **Suggestions:** Claude's are native and cheap once the cache is warm. pi needs a second process on a copy of the session. ACP has an unstable update that agy doesn't send.
- **Titles:** Claude, pi and agy each have a one-shot command. Generic ACP has none, so it needs a hidden session. agy also titles its own sessions.

## 2. Pending messages

|                      | Claude                                      | pi                                    | agy (ACP v1)                                | Generic ACP v1                       | Generic ACP v2                                |
| -------------------- | ------------------------------------------- | ------------------------------------- | ------------------------------------------- | ------------------------------------ | --------------------------------------------- |
| Steer during a Turn  | Yes                                         | Yes                                   | Yes, with a second prompt                   | Undefined                            | Yes: hold or insert is up to the agent        |
| "Read" signal        | `command_lifecycle` `started`, and the echo | `message_start` for the user message  | **None**                                    | None                                 | The `session/prompt` answer, with `messageId` |
| Withdraw one         | `cancel_async_message`                      | No                                    | **No**                                      | No                                   | `$/cancel_request`, best effort               |
| Withdraw all         | `interrupt` with `cancel_queued`            | `clear_queue`                         | Not tested; `session/cancel` stops the Turn | `session/cancel` also stops the Turn | `session/cancel` also stops the Turn          |
| If it was just read  | `cancelled: false`                          | It's missing from the returned list   | n/a                                         | n/a                                  | A normal answer instead of `-32800`           |
| Edit keeps its place | No, it goes last                            | Yes, as all are resent **[Inferred]** | n/a                                         | n/a                                  | No                                            |

"Read" means that the message has joined the model's context. It comes just before the model's next request, not after an answer.

### Claude

**When it reads a steer.** With priority `next`, Claude takes the message when the running tools finish. If the Turn is only writing text, there's no such point: the message waits and starts the next Turn **[Ran]**.

**What it sends** **[Ran]**, in this order:

1. `{"type":"command_lifecycle","command_uuid":"<our uuid>","state":"queued"}`, at once.
2. At the read: the tool result, then the message's echo (`isReplay: true`, same uuid), then `command_lifecycle` with `started`. When the message starts a new Turn, `started` can come before the echo.
3. `completed` when the Turn ends, or `cancelled`.

- The session lists `msg_lifecycle_v1` in its `init` capabilities. The frame itself isn't in the SDK's types, which mention it only in comments ([sdk.d.ts](https://unpkg.com/@anthropic-ai/claude-agent-sdk@0.3.353/sdk.d.ts), `SDKControlInterruptRequest`), so it could change without notice. The echo needs only `--replay-user-messages`, which is documented.
- T3 treats `started` as accepted, never `completed` alone, and also handles `discarded` and `refused` **[T3]** ([ClaudeAdapter.ts:11586](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/apps/server/src/orchestration-v2/Adapters/ClaudeAdapter.ts#L11586)).

**Withdrawing** **[Ran]**, on both 2.1.348 and 2.1.353 unless noted:

- Send `{"subtype":"cancel_async_message","message_uuid":"…"}`. It works on one message among several. The rest were read in order.
- Withdrawn: a `cancelled` lifecycle frame, then `{"cancelled":true,"message_uuid":"…"}`.
- Already read, already withdrawn, or an unknown uuid (all on 2.1.353): `{"cancelled":false}`, with no error and no reason.
- I also sent a cancel the moment a Turn ended with the message still queued. The answer was `cancelled: false`, and the message ran. So `true` is safe to act on, and `false` means "treat it as read, and wait for `started`".
- The types add a rare case: while a message is held out of the queue by a model change or start-up work, `false` can be followed by a later `cancelled` **[Read]**. Follow the lifecycle frame, not the answer alone.

**Editing** is a withdrawal and a new message with a new uuid. The new one goes to the end: editing B in B, C gave C, B **[Ran]**. To keep the order, withdraw every later message too and send them again.

**Interrupting:**

- A plain `interrupt` leaves queued steers alone. Its answer lists them in `still_queued`, and Claude then runs them as the next Turn by itself **[Ran]**. So for a steer Claude already holds, "interrupt and send" is just `interrupt`.
- `interrupt` with `cancel_queued: true` withdraws them all and lists them in `cancelled` **[Ran]**. Capability: `interrupt_cancel_queued_v1`.

**A trap: echoes of merged messages.** When two queued messages start a Turn together, Claude merges them. The first echo has its own text, and the second has _both_ texts **[Ran]**. A client that shows the echoed text shows the first message twice. Messages read in the middle of a Turn echo separately.

T3 doesn't use `cancel_async_message` at the pinned commit. There's no withdrawal there to copy.

### pi

**When it reads a steer.** After the current assistant message and its tools finish, before the next model request **[Read]** ([rpc-commands.md](https://unpkg.com/@earendil-works/pi-coding-agent@1.10.0/docs/rpc-commands.md)). By default it takes **one steer per model reply**, so three steers are read at three different times **[Ran]**. `set_steering_mode` `all` takes them together.

**What it sends** **[Ran]**: `queue_update` with the complete remaining queues, then `message_start` for the user message. Neither carries the id Steady sent. T3 and [PR 419](https://github.com/soodoh/stead/pull/419) match by order. The queue's texts are those _after_ skills and templates are expanded **[Read]**.

**`clear_queue`** empties both queues and returns `{"steering":[…],"followUp":[…]}`. It returns text only, so images are lost unless the client kept them **[Read]**. A message read a moment earlier isn't in the list: after pi had read X of X, Y, the answer was `["Y"]` **[Ran]**.

**Withdrawing one of several works, if each step waits** **[Ran]**:

1. Wait until pi has acknowledged every steer.
2. Send `clear_queue` and wait for the answer.
3. Drop the withdrawn message and send the rest again, in order.

B, C, D without C gave the model B, then D, once each. What goes wrong otherwise:

| Shortcut                                                  | Result                                                                                                                                                     |
| --------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `clear_queue` right behind the steers, without waiting    | **Duplicates.** It overtook them and returned empty lists. The steers then queued, and the resent ones queued again: the model got B, C, D, B, D **[Ran]** |
| Resending with the `steer` command after pi has gone idle | The message sat in the queue with no run to take it for the 2 s I watched **[Ran]**. The source takes it only with the next prompt **[Read]**              |
| Resending with `prompt` and `streamingBehavior: "steer"`  | Safe either way. If pi is idle, the first starts a Turn and the rest queue. Three sent at once kept their order **[Ran]**                                  |

If pi reaches a step boundary between the clear and the resend, the resent messages are read later, or in a new Turn. They aren't lost. If Steady stops between the two, its saved state is the only copy **[Inferred]**.

**Interrupting is different from the docs.** They say `abort` continues queued messages. In 1.10.0 it depends on the moment **[Ran]**:

- **While a tool runs:** pi adds the queued steer to the session, then stops without answering it. The next prompt's context includes it. It looks "read" but gets no reply.
- **While the model is writing:** the steer stays in the queue.
- **`clear_queue`, then `abort`:** the text comes back, and nothing reaches the session. The docs recommend this order.

So "interrupt and send" on pi has to be `clear_queue`, `abort`, then a new prompt.

### agy

agy speaks ACP v1 only: offered v2, it answered v1 **[Ran]**. It reads a second `session/prompt` as a steer **[Read]** (`agy changelog`).

One steer during a running shell command **[Ran]**:

1. The _first_ prompt was answered with `end_turn` within 20 ms, while its command was still running.
2. The command finished 7 seconds later. agy's reply covered both messages.
3. The _second_ prompt was answered at the end.

What follows:

- **There's no read signal.** No `user_message_chunk` came, and nothing else named the steer. T3 guesses: it releases the steer when agy starts a new reply after the previous one's `usage_update` **[T3]** ([AntigravityProtocol.ts:1539](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/apps/server/src/provider/acp/AntigravityProtocol.ts#L1539)). In my run the first output after the steer was the old command's result, so "any output" would be too early.
- **It can't be withdrawn.** `$/cancel_request` for the second prompt was ignored, and agy still answered it **[Ran]**. The method's name isn't in the binary either. agy's own TUI can recall an unsent message, but ACP doesn't expose that.
- **The first prompt's `end_turn` doesn't end the Turn.** An adapter that takes it for the end closes the Turn with a command still running.

### Generic ACP

**v1** doesn't say what a prompt during a Turn does, has no queue, and has no message acceptance signal **[Read]**. `$/cancel_request` is in the stable v1 schema, but a receiver is free to ignore it ([cancellation](https://github.com/agentclientprotocol/agent-client-protocol/blob/15c44e1105511ca4459f8b6a1cd31b8eb92def58/docs/protocol/v1/cancellation.mdx)).

**v2** defines all of this **[Read]** ([Prompts during active work](https://github.com/agentclientprotocol/agent-client-protocol/blob/15c44e1105511ca4459f8b6a1cd31b8eb92def58/docs/protocol/v2/prompt-lifecycle.mdx)):

- A prompt is allowed in any state. The agent inserts it or holds it, in order, and must not refuse it for being busy.
- `session/prompt` is answered when the message is inserted. That's the read signal. The spec says insertion isn't proof that the model has consumed it.
- `$/cancel_request` on a held prompt is best effort. `-32800` means withdrawn, and a normal answer with a `messageId` means it was inserted. Nothing advertises whether an agent honours it.
- "A guaranteed way to remove one held prompt is left to future capabilities." So is advertising steering or queueing, so Stead can't know in advance which one a prompt gets.
- `idempotencyKey` makes a resend after a lost connection safe.

`claude-agent-acp` honours the v2 withdrawal by calling `cancel_async_message` ([session.ts:1821](https://github.com/agentclientprotocol/claude-agent-acp/blob/b7dfedd523be5cac8ea1d60712392ccbe50fdcda/src/v2/session.ts#L1821)) **[Read]**.

### For #436: moving running commands to the background

Facts only. That decision belongs to [#436](https://github.com/soodoh/stead/issues/436).

- On Claude, a steer stays unread, and so can be withdrawn, for as long as the current tools run. Moving them to the background shortens that window to almost nothing.
- Claude has a `background_tasks` control request, for one tool call or all **[Read]**. Not run.
- pi also waits for its tools. I found no RPC command that moves one to the background.
- agy kept its command in the foreground when steered **[Ran]**.

## 3. Suggested replies

|                | Claude                                                               | pi                                               | agy   | Generic ACP                                       |
| -------------- | -------------------------------------------------------------------- | ------------------------------------------------ | ----- | ------------------------------------------------- |
| Native         | Yes                                                                  | No                                               | No    | Unstable update                                   |
| Switched on by | `promptSuggestions: true` in `initialize`, or `--prompt-suggestions` | n/a                                              | n/a   | Client capability `session.promptSuggestions: {}` |
| Arrives        | About 1 s after `result`                                             | When Steady's own run ends                       | Never | Any time, normally after the Turn                 |
| Cost           | One small request on the session's model                             | A process and one request on the session's model | n/a   | The agent's                                       |

### Claude

- **Switching it on:** both ways worked, `initialize` on 2.1.353 and the flag on 2.1.348 **[Ran]**. The flag needs `--print`, stream-json output and `--verbose` **[Read]** ([CLI reference](https://code.claude.com/docs/en/cli-reference)).
- **Shape** **[Ran]**: `{"type":"prompt_suggestion","suggestion":"Write step 2 as code","uuid":"…","session_id":"…"}`. There's one plain string and no reference to a Turn. It came 0.9 to 1.2 s after `result`, outside any Turn.
- **When it's skipped** **[Read]** ([When Claude Code skips suggestions](https://code.claude.com/docs/en/interactive-mode#when-claude-code-skips-suggestions), and `promptSuggestions` in the SDK types):
  - usually after a session's first Turn, and in very short conversations;
  - with a cold prompt cache, after an error, and in plan mode;
  - near or at the usage limit;
  - for most Turns in a run that starts without the user, such as finished background tasks;
  - when the user's `promptSuggestionEnabled` or `CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION` is `false`. The profile's own setting therefore wins.
- Seen here **[Ran]**: none after the first Turn in the session where I waited 12 s for one, and none when the next message was sent right after `result`. Nothing says that a suggestion was skipped, so never wait for one.
- **Cost:** a background request to the session's own model, mostly cache reads **[Read]**. In one tiny Haiku session, two suggestions used about 200 output tokens. By subtraction, the first cost about $0.0008, most of it a 4,300-token cache write, and the second about $0.0002 **[Ran]**. In a long session, expect a cache read of the whole context after each Turn **[Inferred]**.
- **It affects usage figures.** The suggestion's cost isn't in the Turn's own `result`. It shows up in the next one's running `total_cost_usd`, but not in its `usage` **[Ran]**. A per-Turn cost taken by subtraction includes the previous suggestion.

### pi

pi has no suggestion feature in its RPC docs. T3 makes its own **[T3]** ([adapter.ts:3530](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/packages/provider-pi/src/server/adapter.ts#L3530)):

1. Copy the session file to a temporary directory, up to its last complete line.
2. Start a second pi with `--fork <copy> --session-dir <temp>`, on the live model and thinking level. It loads the same extensions and tools, so that the request matches the live one and can reuse its prompt cache.
3. Load a guard extension that blocks every tool call. It also sets the cache key back to the live session's id.
4. Ask: "Predict the human user's next message in their own words, under 20 words…"
5. Give up after 2 minutes. A newer Turn cancels it.

T3 then drops anything with no letters or digits, any reply with control characters, and texts that imitate its own automatic messages ([promptSuggestion.ts](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/packages/provider-core/src/server/promptSuggestion.ts)). It asks only after a completed Turn that a person started.

I checked the core of it: a one-shot on a copy saw the whole conversation, and left the original file unchanged. `--fork` refuses `--no-session`, so the copy needs a directory of its own **[Ran]**. The cache reuse needs a real provider and is unverified.

**Trade-offs:** it works with any model, but each Turn costs a process start plus a full-context request. If the cache isn't reused, that's full price. The user's extensions run a second time, side effects included.

### ACP and agy

- `prompt_suggestions_update` carries `suggestions: [{prompt: ContentBlock[]}]`, best first. Each update replaces the list, and an empty one withdraws it. It's in the **unstable** v1 and v2 schemas only **[Read]** ([RFD](https://github.com/agentclientprotocol/agent-client-protocol/blob/15c44e1105511ca4459f8b6a1cd31b8eb92def58/docs/rfds/prompt-suggestions.mdx)).
- The _client_ advertises it. An agent must not send it otherwise, and has no way to say that it supports it.
- A suggestion may hold a file link as well as text. T3 offers only the first one that is all text **[T3]** ([adapter.ts:8694](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/packages/provider-acp/src/server/adapter.ts#L8694)).
- **agy doesn't support it.** With the capability advertised, nothing came within 6 to 8 s of two completed Turns **[Ran]**, and the update's name isn't in the 1.6.2 binary.
- **Who sends it** **[Read]**: `claude-agent-acp` does ([prompt-suggestions.ts](https://github.com/agentclientprotocol/claude-agent-acp/blob/b7dfedd523be5cac8ea1d60712392ccbe50fdcda/src/prompt-suggestions.ts)). `codex-acp` sends its suggestions only to JetBrains AIR, in a private `_meta` field ([CodexAcpServer.ts:5060](https://github.com/agentclientprotocol/codex-acp/blob/57f271c6448a08bad2a08409aed8fea90f4cee92/src/CodexAcpServer.ts#L5060)). A code search found nothing in Gemini CLI or opencode. I didn't check the other catalogue agents.

## 4. One-shot titles

| Harness     | How                                                                                                     | Checked                                                       |
| ----------- | ------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------- |
| Claude      | `claude -p --no-session-persistence --tools "" --model haiku --output-format json`                      | **[Ran]**: "Fix Flaky Login Test", 0.6 s, $0.0005             |
| pi          | `pi -p --no-session --no-tools --no-mcp --no-skills --no-prompt-templates --no-context-files --model …` | **[Ran]** against the local server                            |
| agy         | `agy --model gemini-4-hydrogen-low --output-format json -p="…"`                                         | **[Ran]**: "Fix flaky login test", 5.8 s, 14,464 input tokens |
| Generic ACP | No one-shot in the protocol. Open a hidden session, prompt it, read the text, close it                  | **[T3]** only                                                 |

- **agy:** the prompt must be attached to the flag (`-p="…"`). With `-p --model …` it takes `--model` as the prompt and stops with an error. The help shows no way to turn off tools or saving, and the answer has a `conversation_id`, so expect a saved conversation each time. T3 uses a hidden ACP session in an empty directory instead, refuses tools, deletes the session files, and won't do it for profiles with global hooks or MCP servers **[T3]** ([AntigravityTextGeneration.ts](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/apps/server/src/textGeneration/AntigravityTextGeneration.ts)).
- **agy also titles its own sessions.** 3 seconds into the first Turn it sent `session_info_update` with `"title":"Run sleep command and echo done"` **[Ran]**. That costs nothing extra. `session_info_update` is in the stable ACP v1 schema, so other agents can do the same.
- **Generic ACP:** T3 opens a session in a temporary directory, cancels every permission request, and deletes the session afterwards **[T3]** ([textGeneration.ts](https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/packages/provider-acp-registry/src/server/textGeneration.ts)). ACP can't switch an agent's tools off, and nothing marks a cheap model, so a title may run on the Thread's own model.

## 5. What each open PR would need added

These are gaps against this ticket, not review findings. I read the PRs at the commits below and didn't run them.

**All three** share one gap: the model has no command to withdraw a message, no event for "queued", "withdrawn" or "couldn't withdraw", no suggestion event, and no capability for either. Today `user_message` with a `command_id` is the only sign that a message was read.

### [PR 423](https://github.com/soodoh/stead/pull/423), Claude (`4b21cae`)

- It already sends steers with priority `next` under a uuid derived from the command id, and reports the echo as `user_message`. **The read signal is there.**
- To add: the `cancel_async_message` request and its answer. The uuid can be derived again after a restart.
- To add: act on `command_lifecycle`, which it parses and drops. At least `cancelled` is needed.
- To add: `promptSuggestions: true` in `initialize`, which is sent empty, and an event for `prompt_suggestion`, which it also parses and drops.
- To check: `user_message` uses the echo's text, so the merged echo in section 2 would repeat a message. Using the text Steady sent avoids it.
- The one-shot launch is [#153](https://github.com/soodoh/stead/issues/153)'s, not this PR's.

### [PR 419](https://github.com/soodoh/stead/pull/419), pi (`70525ba`)

- It already mirrors both queues, matches messages to commands, keeps each message's content with its images, has a `clear_queue` request that holds other commands, and resends with `prompt` and `streamingBehavior`. **Most of a withdrawal exists.** It uses that only after a Turn has ended.
- To add: withdrawing during a Turn. Wait for unacknowledged sends, clear, drop one, and resend the rest.
- To check: its interrupt sends `abort` without clearing the queue first. By the runs above, a steer queued behind a running tool then joins the session unanswered, though the module says such a message starts the next Turn.
- One-shot generation is there, with matching flags.
- Suggestions (L1) need a launch for a copy of the session, and a guard in the Stead extension.

### [PR 418](https://github.com/soodoh/stead/pull/418), generic ACP (`781e1da`)

- `steer` isn't supported yet, and gives a warning. In v2, a `prompt` sent during a Turn already gets its `user_message` when it's answered, which is the right moment.
- To add for v2: `steer`, and `$/cancel_request` for a waiting prompt, with `-32800` meaning withdrawn. Today a refused prompt during a Turn is reported as a `user_message` with an error.
- **For agy ([#162](https://github.com/soodoh/stead/issues/162)):** the v1 code ends the Turn when a prompt is answered. agy answers the first prompt as soon as it's steered, so the flavor must keep the Turn open until the last prompt is answered.
- To add for suggestions (L1): the client capability, the update, and the crate's `unstable_prompt_suggestions` feature. The locked version, 5.9.0, has it.
- To add for titles: `session_info_update` is received and not used. It could become `title_changed`.
- **One-shot doesn't fit.** `one_shot_launch_spec` describes a process that takes a prompt and prints an answer. ACP needs a conversation over stdin, so [#202](https://github.com/soodoh/stead/issues/202)'s runner would have to drive a hidden session. agy could use its `-p` command instead.

## 6. Against the map's settled decisions

Nothing rules a decision out. Four need a qualification:

1. **Three pending states.** They hold for Claude, pi and ACP v2. On agy and other v1 agents, the change from _waiting_ to _read_ can only be guessed.
2. **"Edit or cancel where the harness can withdraw it"** means Claude, pi, and v2 agents that happen to honour the request. On agy, only "interrupt and send" is left. An edit can also lose the race, so the UI needs a "too late, it was read" outcome.
3. **"pi and ACP suggestions in L1."** agy sends none, so its Threads get none. `claude-agent-acp` is the only sender I found that Stead could use. pi's are emulated, with a real cost per Turn, while [ADR 0005](../docs/adr/0005-drive-harnesses-natively-with-acp-as-the-fallback.md) says that Stead never emulates what a harness can't do. The owner may want to confirm that exception.
4. **Titles through the Thread's own harness** work for pi and agy with a command. Generic ACP needs a hidden session, or falls back to the first message. The agent's own title is a third option that the map doesn't mention.

One ordering rule is also open: an unread Claude steer starts the next Turn by itself. If Steady sends its own queue when a Turn ends, the steer goes first, and Claude can merge the two.

## 7. Not verified

- pi with a real provider: cache reuse, and the quality of suggestions.
- Any ACP v2 agent, live. No v2 agent was run.
- Generic ACP agents other than agy, including whether they steer.
- Claude's behaviour near the usage limit, in plan mode, or after an error. The skip rules there are from the docs.
- Claude's `discarded` and `refused` states, and the case where a cancel answers `false` but the message is dropped later.
- Steers with images, on every harness.
- Restarting Steady in the middle of a withdrawal.
- Whether a different profile, model or feature flag changes any of this.

The test sessions ran in new empty directories, with no hooks or MCP servers loaded for Claude. Each harness kept its usual sign-in and settings. The agy runs left test conversations in its history.
