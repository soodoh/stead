# T3 Code changes since v0.1.16

Research for [T3 Code changes since v0.1.16](https://github.com/soodoh/stead/issues/427), part of [Map: Agent tools and control](https://github.com/soodoh/stead/issues/426). Compared on 2026-12-23.

- **Baseline:** tag `v0.1.16` (`64fe9a63cd`, 2026-12-12).
- **Target:** commit [`9c40f3923a`](https://github.com/pingdotgg/t3code/tree/9c40f3923a1e1533d021d264ef7c9c517627d5da) (2026-12-23). `v0.1.17` came out on 2026-12-18, so part of this is only in 0.1.18 nightlies.
- **Size:** 4,279 commits: 3,123 `fix`, 893 `perf`, 117 `feat`.

**Placements here are suggestions.** The owner decides them in a later ticket. They apply the map's v1 test: work joins v1 only if switching off T3 would lose something the owner uses, or break an agent flow.

Citations are `path:line` at the target commit. `U/` means `docs/user/`, `S:` means `packages/contracts/src/settings.ts`, `O:` means `packages/contracts/src/orchestratorMcp.ts`, and `TK/` means `apps/server/src/mcp/toolkits/`. A short hash is a T3 commit, used where no doc page or setting describes the change.

## Answer

1. **Little of this needs v1 work.** The one wholly new feature area is agent-made phone Home Screen widgets. The rest extends features the roadmap already places.
2. **The agent tool list barely changed:** 118 tool names became 121. The three new ones are `t3_widget_set`, `t3_widget_list` and `t3_widget_delete`, all behind a feature flag. None was removed. Several existing tools gained inputs.
3. **Three changes matter most for v1 features,** and none has a roadmap row. The first table below has the smaller ones:
   - steering Claude now moves running commands to the background, so the steer is read at once;
   - only a PR the Thread owns should archive that Thread, not one linked for context;
   - a refused resume at reset is retried.
4. **Three roadmap rows give a wrong reason, and three have outdated facts.** Two more are out of date because of this map's own decisions. None of the first six needs a new placement. See [Rows to correct](#rows-to-correct).
5. **One gap predates this range:** the roadmap has no row for host-pressure warnings (low memory, low disk, overload), which v0.1.16 already had.

## Items with no accurate row

### Behaviour that touches v1 features

| Item | What it does | Source | Closest row | Suggested |
| --- | --- | --- | --- | --- |
| Steering moves work to the background | When you steer Claude, T3 at once asks it to background eligible shell commands and subagents, so Claude reads the message while they continue. At v0.1.16 a steer waited for the active tool calls. T3 calls the SDK's `backgroundTasks(toolUseId)`, skips a call that later calls in its batch wait on, and retries when Claude answers "not yet". OpenCode 2 gets the same treatment | `U/providers-claude.md:42`, `apps/server/src/orchestration-v2/Adapters/ClaudeAdapter.ts:11455-11535`, `U/providers-opencode.md:10` | Queue and steer | **v1** for Claude, L2 for OpenCode. The owner steers often, and the harness spec already sends `background_tasks` for Subagents |
| Which PR may archive a Thread | A PR settles a Thread if you opened it there, checked it out there or linked it yourself. An agent linking a PR for context doesn't count, and one open linked PR blocks settling. `t3_thread_launch` takes `reviewPullRequest` for a dedicated review Thread | `U/thread-sidebar.md:108-113`, `TK/project/tools.ts:176` | Auto-archive (on PR merge or close) | **v1**, as a rule in the existing feature. Stead's link tools also let agents link PRs, so the same wrong archive can happen |
| Retry of a refused resume | If the provider refuses a scheduled resume and gives no new reset time, T3 retries after 2, 5 and 15 minutes | `U/thread-sidebar.md:122` | Usage-limit banner, Resume at reset | **v1**, as a detail of Resume at reset. Otherwise one refusal strands the Thread |
| Optional fields on secret cards | A `request_secret` field can be marked `optional`. If left empty, it is missing from the result | `O:1069` | `request_secret` | **v1**, with the tool, which this map already moved to v1. It's one flag |
| Reuse of a saved sudo password | T3 tells agents to reuse a Thread's sudo password file for 24 hours on the same user and host, instead of asking again | `packages/provider-core/src/server/orchestrationInstructions.ts:46` | `request_secret` | Decide in the `request_secret` ticket. It saves repeat prompts but keeps the password readable for longer |
| Reading your own Thread after compaction | T3 tells agents to use `t3_thread_read` on their own Thread to look back past a compaction, never a transcript file | `orchestrationInstructions.ts:42` | `thread_read` | **v1**, as a line in Stead's instructions if it fits in 1 KB. The tool is already v1 |
| Reusing a reviewer | The instructions now let an agent message a finished delegate to keep working with it. At v0.1.16 every re-check had to be a new delegate | `orchestrationInstructions.ts:35-37` | Delegation; `thread_send` | v1 through `stead thread send`. The rest is wording for the instructions ticket |

### New features

| Item | What it does | Source | Closest row | Suggested |
| --- | --- | --- | --- | --- |
| Phone Home Screen widgets | An agent builds a widget from text, gauges, lists, buttons, checklists and counters. A scheduled task can refresh it, taps sync back, and buttons open a URL, message the Thread or run a task. Off unless `T3CODE_FEATURE_FLAGS=home_widgets`, and the released mobile app can't place one yet | `U/home-screen-widgets.md:3-32`, `packages/contracts/src/homeWidget.ts`, `packages/shared/src/FeatureFlags.ts:18` | Native mobile push; Tauri apps | **L4**. It needs a native app with a widget extension; the web UI's Home Screen app can't provide one |
| Widget agent tools | `t3_widget_set`, `t3_widget_list`, `t3_widget_delete` | `TK/homeWidgets/tools.ts:23-55`, `apps/server/src/mcp/McpHttpServer.ts:1655-1662` | T3's control-plane tools (never) | **L4** as `stead` CLI commands. `STEAD_THREAD` names the calling Thread, so the map's MCP test isn't met |
| Pasted API keys kept out of chat | Pasting text with recognised keys turns them into chips. **Secure all** saves each to a private file for about 24 hours and puts only the reference in the message. If a secret card is open, one pasted key fills it. There is also an "add secret" action | `U/secrets.md:29-37`, `packages/contracts/src/rpc.ts:733`, `431cfeb14f` | `request_secret` | **L1**. The secret card covers the agent-asks case in v1. This covers the owner pasting a key unprompted |
| Usage from the CLI | `t3 usage limits`, `tokens` and `cost` print JSON. They never refresh providers | `U/usage.md:19-31`, `apps/server/src/cli/usage.ts:282-294` | Quota per billing provider; Cost and tokens page | **L1** as `stead usage`. I found no such command in the [stead core](https://github.com/soodoh/stead/issues/128) spec. It fits "the CLI is the agents' control plane", so it's a cheap v1 candidate if agents should pick a profile by quota |
| GitHub account per owner or repo | With several `gh` logins, choose one per repository owner or per Project. T3 also passes that login's token to most agents as `GH_TOKEN` | `U/source-control.md:20-26`, `apps/server/src/orchestration-v2/RuntimePolicy.ts:207-216` | GitHub through the ambient `gh` login | **L2**, with the other forges. A profile's own environment can set `GH_TOKEN` in v1. Move it up if the owner uses more than one login, which I didn't check |
| Remembered approvals for T3's tools | "Always allow in this project" for a built-in T3 tool, per Codex instance, with a page to revoke | `U/permission-modes.md:16-20`, `S:1825` | Approvals with portable levels | **L2**, with native Codex. Check in v1 that Stead's own MCP tools don't ask on every call |
| Codex organisation limits on permission modes | Hides the modes that managed requirements rule out | `U/permission-modes.md:37` | Native Codex | **L2**, part of that adapter |
| Claude in Chrome on by default | New Claude sessions get the extension when it's installed on that machine and nothing says otherwise. T3 sets `CLAUDE_CODE_ENABLE_CFC=1` | `U/providers-claude.md:52-62`, `ClaudeAdapter.ts:2928-2932`, `:7001-7015` | The streamed preview browser | **L6**, as an input to the browser map. Until then `--chrome` in a profile's arguments does it |
| Terminal links open in the Thread's browser | On Linux, `BROWSER` points at `t3 browser open`, so `gh auth login --web` opens a tab the user can see remotely | `U/terminal.md:17-28`, `U/cli.md:51` | Port forwarding and `previewUrl` (L3); preview browser | **L6**. It needs a browser tab owned by the Thread |
| Command MCP servers started on demand | The Labs MCP gateway caches a server's tool list and starts it on first use, for Claude. **Start with every Claude session** opts a server out | `U/tools.md:75-101`, `S:1686` | Steady-managed MCP registry (L3); OAuth gateway (never) | **never**. Each profile keeps its own MCP config, and T3's version needs many exceptions |
| Deleting old tool calls | A Labs setting. Past 1 GiB, it permanently deletes tool calls and reasoning: Subagents after 2 idle days, other Threads after 30, and before a compaction after 2 days | `U/background-service.md:94-102`, `S:1548` | OTLP, history charts, storage cleanup (L3) | **L3**, only after an ADR. The Thread log is the system of record ([ADR 0006](https://github.com/soodoh/stead/blob/main/docs/adr/0006-the-thread-log-is-the-system-of-record.md)), and deletion conflicts with that |
| Moving heavy Threads off an overloaded machine | The host-pressure notice offers to move Threads to another machine. macOS low-memory warnings now show agent memory use | `eab4a27cb2`, `8cb9a58986`, `U/background-service.md:58-66` | Moving a Thread to another machine | **L5** for the offer. For the warning itself, see [the baseline gap](#a-gap-that-predates-this-range) |
| Masking for screen sharing | A Labs switch hides detected emails, IP addresses and API keys on screen | `apps/web/src/components/settings/LabsSettingsPanel.tsx:199-206`, `S:703` | none | **L5**, with the recorded demos and other users |
| Raw audio messages | Sends a recording to a model that accepts audio, with no transcription | `U/voice-input.md:5-15` | Voice input and read-aloud | **L4**, with voice |
| GitHub artifacts on a PR | The PR page, and `pull_request_read` with `artifacts`, show PR artifacts | `5828375cee`, `TK/pullRequests/tools.ts:607`, `:781-789` | PR list and detail | **L1** for the page, **L2** for the tool. It's polish |

### Smaller additions

| Item | Source | Closest row | Suggested |
| --- | --- | --- | --- |
| `:skill-name` inserts a skill's text into the draft for editing | `U/composer.md:170` | `/` menu with a `$` alias | **L1**, polish. `$` covers invoking |
| Filter the Thread list by Environment | `U/thread-sidebar.md:5-9` | Projects grouped across Environments | **L1**. Useful once two Environments are busy |
| Jump to the previous or next prompt; switch Threads by recent use; mark read or unread; change effort without the picker | `U/keybindings.md:20`, `:88-94` | Global key layer, `keys.toml` | **L1**. `prefix l` already goes to the last Thread |
| Open a Thread at your last message | `S:623` | Streaming timeline | **L1**, a per-Device preference |
| Open the Thread that a message or launch came from | `2f1300481e` | Delegation | **L1**, polish |
| iOS App Intents (Siri, Shortcuts, Spotlight), custom swipe actions, video from the camera | `6b9b8460a3`, `12de944f25`, `79b50ac5c9` | Tauri mobile app | **L4** |
| Choice not to resize attached images | `0266920110` | Image and PDF attachments | **L1** |
| Scheduled runs can steer a busy agent (`sendMode: auto`), and a run with no reply archives itself quietly | `U/project-settings.md:59-60`, `O:976` | Scheduled tasks (never); `stead schedule` (L3) | **L3**, as options of that helper |

## Changed inputs on existing agent tools

None of these changes a placement. They matter to the tickets that shape Stead's own tools.

| Tool | Change | Source |
| --- | --- | --- |
| `t3_thread_list` | `archived` lists archived Threads. `clientRequestId` finds a launch whose reply was lost, without a second launch | `O:443`, `O:451` |
| `t3_thread_wait` | Returns `pendingQuestionRequestIds`, so a waiter learns a question is open | `O:716` |
| `t3_thread_list`, `t3_thread_read` | `movedTo` marks the stale copy of a moved Thread | `O:261-266` |
| `orchestrator_capabilities` | `refresh` re-checks each provider's models | `O:771` |
| `t3_thread_send_attachments` | Now has a retry key | `TK/attachment/tools.ts:53-58` |
| `t3_thread_organize` | Snoozing without a time never wakes | `TK/thread/tools.ts:39` |
| `t3_thread_group` | Groups have an icon and colour | `TK/thread/tools.ts:86` |
| `t3_theme_set` | Also arranges the rows of T3's own Thread list | `TK/theme/tools.ts:60-65` |
| `t3_environment_preferences_update` | Can rename the Environment | `TK/environment/tools.ts:86-92` |
| `pull_request_create` | Joins the base PR's stack unless `stack: false` | `TK/pullRequests/tools.ts:844-846` |
| `t3_worktree_handoff` | The next Turn resumes on its own | `TK/worktree/tools.ts:30` |
| `t3 thread send` (CLI) | `--fresh` starts a new session in the same Thread | `U/outside-agents.md:61` |

T3 now also requires that anything a user can trigger be reachable by an agent tool (`docs/internals/18_client-parity.md:33-35`).

## Rows to correct

### Wrong reason, or outdated fact

| Row | What is wrong | Evidence | Placement |
| --- | --- | --- | --- |
| Prompt suggestions, idle compaction, `/goal` status (L1): "Only Claude has native suggestions, and ACP's are unstable" | T3 now supports suggestions for Claude, Codex, Pi and ACP agents. The Codex part was already in v0.1.16. "ACP's are unstable" is still true: the schema marks them so | `U/composer.md:86-92`, `packages/provider-acp/src/server/adapter.ts:3861`, `:8737`, `packages/provider-pi/src/server/adapter.ts:56-59`, `packages/effect-acp/src/_generated/schema-v1.gen.ts:3198` | L1 still fits |
| Background compaction (never): "It forks Claude's undocumented transcript" | True of T3's Claude version, which still calls `forkSession`. But Claude Code has its own `precomputeCompactionEnabled` setting, and OpenCode 2.3.1+ prepares the summary itself | `ClaudeAdapter.ts:18025`, `:18005`, `U/providers-claude.md:32`, `U/providers-opencode.md:22-26` | "never" still fits for Stead building it. Suggested reason: the harness does it itself |
| The MCP OAuth gateway, MCP Apps, OAuth server (never): "Identity comes from the holder, so no tokens are needed" | That explains only the OAuth server. The gateway signs T3 in to *other* MCP servers for the agents, and now also starts command servers | `U/tools.md:71-101`, `S:1684` | "never" still fits. Suggested reason: harnesses sign in to their own servers |
| T3's 93 per-Device client keys | Now 104. Server keys went from 99 to 107 | `S:468`, `S:1533`; counted by script | No change. State that the count is for v0.1.16 |
| Managed policy (117 dot-paths) | Has grown: T3's own policy fixture went from 93 to 99 settings. A policy can also come from a signed URL | `apps/server/src/policy/fixtures/current.json`, `U/managed-policy.md:48-76` | "never" still fits |
| Bitbucket, …, TanStack Source (never) | The reason holds, but TanStack Source is no longer behind a flag, and Bitbucket gained CI logs and re-runs | `U/source-control.md:18`, `:28-31` | No change |

### Wrong because of decisions on this map

| Row | Why |
| --- | --- |
| `request_secret`, …, waking the parent (L1): "The `stead` CLI covers v1" | The map moved `request_secret` and waking the parent to v1. The rest of the row can stay in L1 |
| The streamed preview browser, `preview_*`, devices (never): "Agents bring their own browser or device tooling" | The map moved them to L6 |

The page's first line and its link to the v0.1.16 inventory also need the new baseline.

## A gap that predates this range

**Host-pressure warnings.** v0.1.16 already warned about low memory, low disk and an overloaded machine, naming the agents using the most memory (`docs/user/background-service.md:58` at `v0.1.16`). This range added a separate "Disk I/O waits" warning (`U/background-service.md:58-66`). The roadmap has OOM protection and `stead doctor`, but no row for a warning. Suggested: **L3**, beside the resource-history charts, or **v1** for low disk alone, because Steady runs unattended on docker-host.

## Changes already covered by an accurate row

| Change | Source | Row that covers it |
| --- | --- | --- |
| Automatic updates of provider CLIs | `U/updating.md:45` | Installing or updating harnesses (never) |
| Updates downloaded in advance | `U/updating.md:7` | Self-update (never) |
| Telemetry levels Off, Minimal (default) and Full; agent feedback on when the user asks for it | `U/telemetry.md:3`, `S:441`, `S:1556` | Product telemetry and agent feedback (never) |
| T3 Connect uses a direct LAN or Tailscale path, and shows join requests on the desktop | `U/remote-access.md:7`, `:23` | T3 Connect (never) |
| Moving a Thread with no Project | `U/remote-access.md:121` | Peer links and moving a Thread (L5) |
| Thread groups: icons, colours, and creating them on mobile | `U/thread-sidebar.md:54-76` | Snooze, Thread groups (L1) |
| `/fork` | `U/composer.md:174` | Fork (v1) |
| File links in a dialog, copy a file to the clipboard, warning on edit conflicts | `U/diffs.md:22-26`, `U/composer.md:210` | Built-in file viewer (never) |
| Git actions hidden by default | `U/source-control.md:39` | Built-in commit and push (never in v1). T3 hiding its own supports that choice |
| Finding text inside HTML renders | `U/html-renders.md:9` | HTML renders (L1) |
| Usage limits in Thread details, by account | `6d3c53d6ad`, `e081e5a9ac` | Quota per billing provider (v1) |
| Notifications only when a Thread needs you | `S:476` | Native notifications (v1). The [steady core](https://github.com/soodoh/stead/issues/97) spec already has a switch per kind |
| Codex "Persistent" effort | `U/providers-codex.md:50` | Native Codex (L2) |
| MCP servers editable on mobile and listed per Project | `U/tools.md:10`, `:119` | Steady-managed MCP registry (L3) |
| Stacks linked and merged together | `0b4ff48f24` | PR stacks (never) |
| PR watch also wakes on checks that need a maintainer's approval | `U/source-control.md:89` | PR watch (L2) |

## Notes for the harness-quirks page

Fixes in this range that point at behaviour Stead's v1 adapters will also meet:

- **ACP usage:** some older agents report cumulative session totals in `PromptResponse.usage`, which inflates per-turn counts (`U/providers-acp.md:43-45`).
- **ACP slash commands:** T3 used to send a prompt starting with `/` without its instructions. An absolute path also starts with `/`, so that lost context (`feeecd8178`).
- **Claude background moves:** when T3 backgrounded a command, Claude blamed the user for it until T3 fixed that (`0633beaea7`).
- **Claude and dev servers:** switching to a compacted copy of a session stopped servers the agent had started (`58bc331d9d`).
- **Claude approvals:** a background agent can ask for approval after its parent has replied (`424926e287`).
- **Codex managed requirements:** a Thread fails if they forbid full access and the client asks for it (`77bb1d2419`).

## Removed

- No user guide and no agent tool was removed. The `tanstack_source` feature flag went away because the feature is always on (`packages/shared/src/FeatureFlags.ts`).
- MCP startup warnings and **Sign in** moved from the chat to Settings → Tools (`50fa02dd91`, `U/providers-claude.md:50`).

## Method and limits

- **Read in full:** the diffs of `docs/user` (except `telemetry.md`, read in part), the tool definitions in `apps/server/src/mcp/toolkits`, and the agent instructions up to the ACP helpers. **Read for changed fields:** the settings and tool contracts. **By script:** tool names, settings keys, RPC names, CLI commands and environment variables at both refs.
- **By title only:** the 117 `feat` commits, and a keyword filter over the `fix` and `perf` commits. A user-visible change hidden in a plainly titled fix could be missing.
- **Nothing was run.** Behaviour comes from docs and code. Commit messages have almost no body text, so rows that cite only a hash rest on the commit's title and changed files.
- **Not checked:** which T3 version the owner runs now, whether they use anything added in this range, how many `gh` logins they have, the exact new count of policy dot-paths, and Anthropic's own docs for `precomputeCompactionEnabled` and `CLAUDE_CODE_ENABLE_CFC`.
