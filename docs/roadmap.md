# Roadmap: every T3 Code feature in v1, later, or never

This page places every feature of T3 Code for Stead, up to commit [`9c40f39`](https://github.com/pingdotgg/t3code/tree/9c40f3923a1e1533d021d264ef7c9c517627d5da) (2026-12-23), as one of the following:

- **v1**: needed before the owner can switch off their T3 Code container;
- **later**, with a phase, or **unscheduled**: wanted, but in no phase yet;
- **never**.

Each placement has a one-line reason. The feature list comes from [T3 server feature and settings inventory][15], which covers v0.1.16, and [T3 Code changes since v0.1.16][427]. Counts of T3's settings are for v0.1.16. The placements come from the closed tickets on [Map: Stead][14] and the maps after it, and every row links to its source. [Roadmap gaps][82] placed the features no earlier ticket had decided, and ordered the later phases.

Stead takes T3's ideas, not its code or its wire protocol ([ADR 0003](adr/0003-rust-client-and-daemon-independent-of-t3.md)). So "v1" means Stead has its own version of the feature, not a compatible one.

## Phases

**v1** ends when the owner can switch off T3 Code. That means interactive daily driving, all of their workflows, and editing every setting from `stead`. Inside v1, the build follows the milestones below.

The later phases group related work. L1 starts right after the M5 switch-off. L2 to L6 have no order between them: each starts when its trigger fires, and their numbers are only labels ([Roadmap gaps][82]).

| Phase | Theme | What starts it |
| --- | --- | --- |
| **L1: Daily-driver polish** | Extras in the TUI and web UI the owner already uses | right after M5 Switch-off |
| **L2: More harnesses and forges** | native adapters, more migration sources, GitLab/Forgejo | a second forge brings the forge MCP tools ([ADR 0012](adr/0012-steadys-mcp-server-is-a-small-caller-bound-tool-set.md)) |
| **L3: Automation extras** | workflow API, triggers, secrets, observability | when the owner's workflows need them |
| **L4: Native apps** | Tauri desktop and mobile, native push, Watch, voice | native push needs its own ADR first |
| **L5: Many machines and other users** | peer links, moving Threads, outside agents, publishing, the docs website, Device roles | when Stead has other users, or the owner works across machines |
| **L6: Browser and devices** | browser Tabs that the owner and agents share, and simulators | after M5, when the owner starts its map. That map begins with a prototype of extensions and streaming ([Browser research][429]) |

## v1 milestones

v1 is built in vertical milestones, decided in [v1 build order and spec boundaries][76]. Each one ends in something the owner can use and cuts across every component. They are the GitHub milestones `M0`–`M5`.

The T3 dispatcher ignores GitHub milestones, so each milestone has a `ready-for-human` gate issue, "M*n* accepted". It is blocked by every ticket in its milestone, it blocks every ticket in the next one, and it carries the acceptance check below.

| Milestone | Ends with | Gate acceptance |
| --- | --- | --- |
| **M0 Scaffold** | the workspace, `mise run check`, the CI jobs, and the T3 worker's `verificationChecks` | both merged, and `mise run check` green on `main` |
| **M1 Walking skeleton** | `stead` auto-starts a local `steady`. One Claude Thread runs through a holder and renders in the TUI | the `kill -9` and `execve` durability tests pass |
| **M2 Local daily driver** | interactive use on the owner's Mac: pi and ACP, approvals, steer and queue, Worktrees, checkpoints and Rewind, Terminals, settings, native notifications, history migration, the project picker and All Projects, and the Usage page | a week of driving it locally |
| **M3 Remote daily driver** | releases, SSH and Tailscale Routes, Device pairing and the busy query. Steady runs beside `t3code` on docker-host for interactive use. The README and install guides cover any setup | interactive use on docker-host, a clean Linux VM installed from the archive, and the published image under plain Compose |
| **M4 Automation and phone** | the workflow engine, the MCP server, the Workflows, Pull requests and Issues pages, workflow asks in Needs you, the web UI and Web Push, and the global workflows-off switch | the iPhone and Watch checks, and workflows running with `t3code` stopped |
| **M5 Switch-off** | Steady's workflows on and `t3code` stopped | 30 days with no rollback |

Eight specs describe the work, written in this order: protocol and Thread log, harness core, steady core, steady automation, stead core, stead terminals, stead pages, and the web UI. Each spec's tickets carry their milestone. The TypeScript client is built beside the protocol from M1, so both clients pass every fixture at each gate, while the web UI itself lands in M4.

## Threads and the agent loop

| Feature | Placement | Reason | Source |
| --- | --- | --- | --- |
| Streaming timeline: Markdown, activity log with live output, todo and plan cards, context meter | v1 | It's the core of daily driving, and all four adapters report a context window | [Agent loop][28] |
| Conversation settings: how thoughts, tool calls, command output, Subagents, messages and finished Turns show, with presets in the Settings View | v1 | One setting per kind of thing replaces T3's activity filter. They're per Device | [Conversation prototype][445] |
| Motion: a spinner and timer, a shimmer on the live row, and text revealed at a steady pace; `full`, `reduced` or `off` | v1 | It shows that the agent is alive, and `off` suits slow connections | [Conversation prototype][445] |
| Drawing Mermaid and maths in messages | unscheduled | They show as their source. Drawing them needs a renderer on top of inline images | [TUI parity][447] |
| Interrupt and Stop (Stop also stops the Threads a Thread launched) | v1 | It's basic control | [Agent loop][28] |
| Queue and steer, with edit, cancel and reorder | v1 | The owner steers often. Steady holds the queue, so it survives restarts | [Agent loop][28] |
| Pending messages above the composer: queued, or sent but unread, with edit and cancel of an unread steer where the harness can withdraw it. Once read, a message moves into the conversation | v1 | Claude and pi can withdraw a steer. agy can't, and never says it read one | [Harness support][442], [Composer prototype][444] |
| Steer by interrupting and restarting | never | Capabilities are never emulated. Harnesses that can't steer get queue plus "interrupt and send" | [ADR 0005](adr/0005-drive-harnesses-natively-with-acp-as-the-fallback.md) |
| The owner's steer of Claude moves running commands and Subagents to the background, so Claude reads it at once | v1 for Claude; L2 for OpenCode, with its native driver | The owner steers often, and Claude does this itself. Steers from agents and workflows wait for the running tools | [v1 details from T3][436] |
| **Background work**: a count and list on the Thread, Stop, and telling the agent what was lost when its process is replaced | v1 | Without it, a Thread looks finished while its work still runs | [Background work][439] |
| Tracking Claude's scheduled wake-ups | L1 | They're in none of Claude's lists of running work. The Turns they start show in v1 | [Background work][439] |
| Stead's instructions: a fixed text under 1 KB, added to each Harness's own prompt, with a per-profile off switch | v1 | Agents need to know about the `stead` CLI, delegation and Secret requests. An editable text and a skill aren't planned | [Stead's instructions][434] |
| A hand-run eval of how agents use Stead's tools, CLI and instructions | v1, but it blocks no gate | It costs quota, so it never runs in CI | [Stead's instructions][434] |
| Structured questions, with the composer as the "Other" answer | v1 | The owner answers them, and steering into an open question failed an agy turn. pi has no question tool, so the Stead pi extension adds one | [Agent loop][28], [Agent questions](https://github.com/soodoh/stead/issues/430) |
| Async questions, which the agent asks while it keeps working | L2, with native Codex | No v1 adapter has them. The Thread log reserves a flag for them | [Agent questions](https://github.com/soodoh/stead/issues/430) |
| An `ask_user` MCP tool for ACP agents without question forms | L2, when the owner uses such a harness | Claude and agy have their own questions, and the Stead pi extension covers pi. Until then these agents ask in text | [Agent questions](https://github.com/soodoh/stead/issues/430) |
| Approvals with portable levels, plan mode and Implement | v1 | Workflows use plan mode and approvals. The Shift-Tab cycle came from the views ticket | [Agent loop][28], [Views][37] |
| Switching model, effort, model options or Harness profile mid-Thread | v1 | The owner switches after usage limits. The continuation key decides native resume or Handoff | [Thread model][25] |
| **Model options**: switches and choices that only some models have, as the Harness reports them, with defaults in `threads.default_model` | v1 | Each Harness and model has its own. Stead shows what is reported and hides the rest | [Model options][model-options] |
| A list of each Harness profile's models and effort levels | v1 | Thread options and New thread offer a model before a session exists | [Model options][model-options] |
| Portable Handoff between harnesses | v1 | Any cross-harness switch needs it | [Thread model][25] |
| Native session synthesis (starting with Claude ⇄ pi) | L2 | It writes undocumented formats. The adapter seam exists in v1 | [ADR 0006](adr/0006-the-thread-log-is-the-system-of-record.md) |
| Subagents nested in the parent, with Stop, Background and Steer where the wire allows, otherwise "via parent" | v1 | Code-review subagent pairs are common in the owner's work | [Thread model][25], [Projects placement][29] |
| Delegation across harnesses (`delegate_task`, `task_status`, `task_answer`, `task_cancel`), with an optional model and effort | v1 | It becomes **Delegated threads** on Steady's MCP server | [Agent tools][36], [Delegation][431] |
| A cap on repeated delegation | L1, if it ever happens | Depth 3, usage limits and Stop are enough in v1 | [Delegation][431] |
| Fork | v1 | It's cheap given the Thread log, and native where the harness can fork | [Thread model][25] |
| Conversation Rewind (marks items, never deletes them) | v1 | The Thread log is the record. Rewind is native or a Handoff | [Thread model][25] |
| "Edit from here": Rewind to before one of the owner's messages and put it back in the composer | v1 | It's Rewind plus filling the composer | [TUI parity][447] |
| File Rewind from Steady's git-ref checkpoints | v1 | Harnesses restore files unreliably. The same refs build turn diffs | [ADR 0008](adr/0008-steady-checkpoints-files-in-hidden-git-refs.md) |
| Thread search (FTS5 trigram over every Thread) | v1 | It has one index covering workflow, archived, migrated and Subagent content | [Thread model][25] |
| Find in Thread, copy message or id, rename, delete, ↑ prompt recall, unread state | v1 | Basic navigation. The read watermark is shared across Devices | [Agent loop][28] |
| Pin, Archive (formerly Settle), Delete, auto-archive (after N days, once its last **Owned pull request** merges or closes, at the end of a workflow step) | v1 | The owner archives, and about 800 workflow Threads have to stay out of the way. A PR linked only for context never archives a Thread | [Pages][52], [v1 details from T3][436] |
| Drafts (an empty Thread at New thread, unsent text kept per Thread) | v1 | It came from the pages prototype | [Pages][52] |
| T3's hidden Archive state | never | Archive took Settle's role. Delete is permanent | [Pages][52] |
| **Fresh session** (`/clear`) | v1 | The owner uses `/clear` | [Agent loop][28] |
| `/goal` and `/compact` passed through | v1 | They're harness commands. pi's `/compact` maps to its RPC | [Agent loop][28] |
| One `/` menu with a `$` skill alias, as a popover above the composer | v1 | The owner uses `$skills`. Stead's own commands are `/model`, `/clear` and `/fork`; its other actions are keys and Command Palette entries | [Agent loop][28], [Composer prototype][444] |
| Chips for commands, skills, files and images, and Markdown styled while typing | v1 | The text stays plain, and what's sent is what was typed | [Composer prototype][444] |
| Slash commands only the harness's own TUI can run, and opening a Thread's Harness session in that TUI | never | T3 has neither, and Stead's own UI should be good enough. The harness's CLI still runs in any Terminal, and Turns it adds to the Thread's current session are brought in | [TUI parity][443] |
| Commands that configure only the harness's TUI (`/theme`, `/vim`, …) | never | They mean nothing in Stead | [Harness roster][24] |
| `@` file paths, plus image and PDF attachments as native blocks, including clipboard image paste, pasted paths and "Attach file…" | v1 | Attaching a file is basic. Unsupported types are sent as a path. `@` on an image also attaches it | [Agent loop][28], [Images][446] |
| Images that tools return, stored with the Thread and shown as one line that opens in the system viewer | v1 | An image not stored in v1 couldn't be shown later | [Images][446] |
| Images drawn inline, with Kitty graphics and Unicode placeholders | L1 | Until then, and in terminals without them, an image is one line | [Terminal images][441], [Images][446] |
| Pasting an image into a `stead` that runs over SSH (OSC 5522) | unscheduled | herdr blocks it and crossterm can't parse it. Copying the file over and pasting its path works | [Terminal images][441], [Images][446] |
| Titles from a text-generation profile, refined once. With no Claude profile, the Thread's own harness writes them where it can. Otherwise the title is the truncated first message | v1 | The same mechanism writes commit, PR and branch text | [Pages][52], [TUI parity][447] |
| Text generation calling a model API directly | L1 | Harness one-shots cover v1 | [Agent loop][28] |
| Usage-limit banner, Resume now and Resume at reset (per Thread), with a refused resume retried after 2, 5, then 15 minutes | v1 | The owner hits limits and switches profile. Without retries, one refusal strands the Thread | [Agent loop][28], [v1 details from T3][436] |
| Global auto-resume after usage limits; a fallback model when usage runs out | L1 | Per-Thread resume covers v1 | [Agent loop][28], [Settings][35] |
| Continue after interruption (a reboot or a holder crash) | v1 | T3 has it, and the owner expects Threads to resume | [Process model][27] |
| Prompt stash, quote/cite, `@` for Threads, Projects and models, auto-attaching large pastes | L1 | The owner has never used `@`-mentions, and the rest are rarely needed | [Agent loop][28], [TUI parity][440] |
| `:skill-name` inserting a skill's text; jumping to the previous or next prompt; opening a Thread at the owner's last message; sending images unresized | L1 | They're polish | [T3 changes][427] |
| Question attachments | L1 | They're rarely used | [Agent loop][28] |
| Snooze, Thread groups, triage undo | L1 | They're unused today. Every triage action already has an inverse | [Agent loop][28] |
| Multi-model fan-out; per-Thread MCP and skill overrides | L1 | They're unused | [Agent loop][28] |
| Suggested replies from Claude | v1 | Claude has them natively, at almost no cost | [Harness support][442] |
| Suggested replies from pi and ACP agents | L1. pi's are off by default | pi has none, so Stead asks a copy of the session, which costs a full request unless the prompt cache is reused. That is measured first. ACP's are unstable, and agy has none | [Harness support][442], [ADR 0005](adr/0005-drive-harnesses-natively-with-acp-as-the-fallback.md) |
| Idle compaction, a `/goal` status display | L1 | They're rarely needed | [Agent loop][28] |
| **Side chats** (`/side` and `/btw`: a Fork sharing the parent's worktree), on any harness | L1 | Fork covers the need until then. How one looks, and how its answer gets back to the parent, is decided in L1 | [TUI parity][440] |
| Rich-text composer, image annotation | never | A terminal composer is plain text | [Agent loop][28] |
| Prompt links (`app.t3.codes` URLs) | never | They need a hosted web app and URL-scheme registration | [Agent loop][28] |
| Background compaction | never | T3's version forks Claude's undocumented transcript, and Claude Code and OpenCode can prepare one themselves | [Agent loop][28], [T3 changes][427] |
| Pop-out windows; drag and hover sidebar features | never | Stead draws its own Tabs and Panes inside one terminal | [Agent loop][28], [ADR 0004](adr/0004-stead-draws-its-own-terminal-tabs-and-panes.md) |
| Push-hook approval as a Thread feature | never | It belongs to a PR-create tool, and v1 has none | [Agent loop][28], [Agent tools][36] |

## Harnesses

| Feature | Placement | Reason | Source |
| --- | --- | --- | --- |
| Native Claude (stream-json and control protocol) | v1 | The owner's main harness. It's richer than `claude-agent-acp` | [ADR 0005](adr/0005-drive-harnesses-natively-with-acp-as-the-fallback.md) |
| Native pi (RPC) | v1 | The owner uses it | [ADR 0005](adr/0005-drive-harnesses-natively-with-acp-as-the-fallback.md) |
| Claude fast mode and ultracode | v1 | The owner asked for both. Fast mode costs more, so Stead says so and shows when it's really on | [Model options][model-options] |
| pi fast mode for Anthropic models, through the Stead pi extension | v1 | pi has no setting for it, but its extensions can add it to a request | [Model options][model-options], [ADR 0005](adr/0005-drive-harnesses-natively-with-acp-as-the-fallback.md) |
| agy (Antigravity) over ACP, with an agy flavor | v1 | The owner uses it. It speaks only ACP v1 | [Harness roster][24] |
| Generic ACP (v2 with a v1 fallback): Gemini CLI, opencode, Copilot, Grok Build, Cursor, Muse, Kiro, fx, Devin, Factory Droid, Kimi, omp, FreeHand, Amp, Codex through `codex-acp` | v1 | It gives broad coverage at ACP's level for one adapter. All of these speak ACP v1. Muse's ACP mode needs `MUSE_EXPERIMENTAL_ACP=on` in its profile, so it's best effort | [Harness roster][24], [Roadmap gaps][82] |
| Native Codex (app-server) | L2 | ACP covers it until then, Fast and Ultrafast speeds included. Service tiers move to the native driver with it | [Harness roster][24] |
| Native Copilot (SDK), the Copilot steering flavor and other vendor flavors | L2 | ACP covers them until then | [Harness roster][24] |
| A pi approval extension | L2 | pi runs at full access in v1 | [Harness roster][24] |
| Native structured output (Codex `outputSchema` first) | L2 | `submit_output` works on every harness | [Agent tools][36] |
| Native Cursor/Grok and Muse drivers (T3 uses the Node-only `@cursor/sdk` and `@muse-code/sdk`) | L2, only if a driver adds what ACP lacks and needs no Node runtime | ACP covers them in v1, and Steady is Rust | [Roadmap gaps][82] |
| Vendor ACP flavors: Kiro and fx text steering, Kiro fork, and T3's quirk fixes for devin, droid, kimi and omp | L2, each when the owner uses that harness | Generic ACP runs them in v1. A flavor only covers known quirks | [Roadmap gaps][82], [ADR 0005](adr/0005-drive-harnesses-natively-with-acp-as-the-fallback.md) |
| T3's native OpenCode driver (HTTP, `opencode serve`) | L2 | It adds fork, rollback, resume and approvals beyond `opencode acp` | [Roadmap gaps][82] |
| Installing or updating harnesses (T3's `provider.install.*`, ACP Registry installs) | never | Stead finds harnesses on PATH or at a profile's `binary_path` | [Harness roster][24] |
| "Always allow" for Stead's own tools, remembered per Project; Codex's organisation limits on permission modes | L2, with native Codex | Stead approves its v1 tools in advance | [T3 changes][427], [MCP tool list][433] |
| Harness sign-in (`provider.auth.*`) | v1 through the harness's own TUI (`/login`), in a sign-in Terminal | The harness owns its login | [Harness roster][24], [stead core][128] |
| pi's project trust: Stead asks once per Project, remembers the answer for all its Worktrees, and passes it to pi at launch | v1 | pi can't ask when Steady runs it, and silently skips the repo's `.pi` files | [TUI parity][443] |
| **Harness profiles** (T3's provider instances) | v1 | The owner runs several Claude and agy instances | [Harness roster][24], [Settings][35] |
| Tested version ranges that warn but never block, and a daily contract-test job | v1 | Upstream harnesses change weekly | [Harness roster][24], [Testing][64] |
| Migrating Claude, agy, pi, Codex, Gemini CLI, opencode and Copilot history in place, on the machine Steady runs on, one Thread per (harness, native session id) | v1 | It keeps the owner's history across cutover, with no session imported twice | [Thread model][25], [ADR 0017](adr/0017-migration-reads-t3-codes-store-as-a-metadata-overlay.md) |
| T3's local `statev2.sqlite` as Migration's metadata overlay (titles, Projects, Worktrees, pin and archive, PR links, multi-session and Subagent threads, forks) | v1 | Harness files hold every session, but only T3 knows how they group and which Project they belong to | [ADR 0017](adr/0017-migration-reads-t3-codes-store-as-a-metadata-overlay.md) |
| Migrating Cursor, FreeHand, Amp and the undocumented catalogue harnesses' history | L2 | Cursor's protobuf store is build-fragile, Amp keeps sessions on its server, and the rest have no documented format | [Thread model][25] |
| Importing T3's message content, Runs or workflow-Run links | never | T3 is never a content source, and Stead has no Run for T3's Runs to refer to | [ADR 0017](adr/0017-migration-reads-t3-codes-store-as-a-metadata-overlay.md) |

## Projects, git, forges and files

| Feature | Placement | Reason | Source |
| --- | --- | --- | --- |
| A Project is one git repo: add, clone (local or remote), rename, remove | v1 | It's the base of everything else | [Projects placement][29] |
| **Project roots**: `[[projects.roots]]` in `steady.toml` with `path`, `depth` (1 by default, at most 3) and `exclude`. Steady scans each root at startup, watches it for new repos, and rescans on overflow. Only git repos count, and it never descends into a repo it found, a linked worktree or a dot-directory. A repo that vanishes leaves a missing Project with its Threads kept. Removing a found Project adds it to `exclude` | v1 | The owner keeps repos under one directory and wants new ones to show up without adding them | [Roadmap gaps][82] |
| Projects grouped by repository across Environments, and an All Projects view | v1 | It came from the pages prototype. The New thread picker searches Projects, zoxide and clone-by-URL; Project roots replace `new_thread.roots` | [Pages][52], [Stead pages spec][132] |
| Filtering the Thread list by Environment | L1 | It helps once two Environments are busy | [T3 changes][427] |
| Scratch Threads with no Project; creating a new empty Project | L1 | They're unused | [Projects placement][29] |
| Multi-repo Projects, task folders, tracked folders, layout commands, submodule scoping | never | A Project is exactly one repo | [Projects placement][29] |
| Sparse checkout, APFS fast checkout, Project pin/archive/icons, autoPull, moving a Thread to another Project | never | They're unused and add complexity | [Projects placement][29] |
| Worktrees made by Steady (Project checkout, new from a base ref, existing) | v1 | Workflows provision worktrees on every run | [Projects placement][29] |
| Worktree cleanup (on by default, only for worktrees Steady made) | v1 | The owner has 13.4 GB of uncleaned worktrees | [Projects placement][29], [Views][37] |
| One per-Project worktree setup command | v1 | It replaces the raw `bun install` in the workflows | [Projects placement][29] |
| Moving a running Thread into a new worktree | L1 | It's unused (`t3_worktree_handoff`: 0 calls) | [Projects placement][29] |
| `t3.json`; a repo-committed config file | L1 as `stead.toml` with a trust prompt | `t3.json` exists in none of the owner's repos | [Settings][35] |
| Project scripts and actions (Dev, Test), and a script's `previewUrl` field (opening it in the system browser is L3) | L1 | They're unused | [Projects placement][29], [Automation placement][30] |
| `runOnSettle`/`stopOnSettle` hooks, dev-server port discovery | never | They're unused. Archiving already ends idle Terminals | [Projects placement][29] |
| Read-only git status (branch, dirty count, ahead/behind, PR badge) | v1 | The owner checks it constantly | [Projects placement][29] |
| Built-in commit, push, pull, branch switch, stash, conflict UI | never in v1; a commit/push/open-PR action is L1 | Agents and the shell do git work (0 GUI calls) | [Projects placement][29] |
| The Commits view | L1 | It's rarely needed | [Projects placement][29] |
| Native diff View (this turn, whole Thread, uncommitted, branch against base) | v1 | It's the owner's most-used T3 panel | [Projects placement][29] |
| Inline diff review comments sent to the composer | L1 | It's polish | [Projects placement][29] |
| GitHub through the ambient `gh` login, with PR and issue links and a PR card | v1 | The owner's forge, and workflows rely on it | [Projects placement][29] |
| Choosing a GitHub login per owner or repository | L2, with the other forges | The owner's Mac has one login. Until then, a profile's environment can set `GH_TOKEN` for its agents | [T3 changes][427] |
| PR list and detail (Summary, Timeline, Code), and Issues pages | v1 | The prototype pulled them into v1 | [Pages][52] |
| Writing reviews, resolving review threads, merging, auto-merge, update branch, editing PRs, label and reviewer pickers, creating issues, saved views, reactions, review guides | L1 | Agents and `gh` do these today | [Pages][52] |
| GitHub Actions artifacts on a PR | L1 on the PR page, L2 as a tool | It's polish | [T3 changes][427] |
| PR watch as a Thread feature (waking the agent on CI or review; the agent-facing tool is L1, see Agent-facing MCP tools) | L2 | It's unused (0 calls) | [Projects placement][29] |
| `#` PR mentions in the composer | L1 | It's polish | [Projects placement][29] |
| GitLab and Forgejo | L2 | They go behind the forge interface, together with the forge MCP tools | [Projects placement][29], [Agent tools][36] |
| Bitbucket, Azure DevOps, GitCafe, Cursor Origin, TanStack Source, Linear, Jira | never | The owner doesn't use them | [Projects placement][29] |
| A CI-log viewer and re-running checks | never | Agents and `gh run` do that | [Pages][52] |
| PR stacks, cross-Environment PR routing, the GitHub star prompt | never | They're unused | [Projects placement][29] |
| Fuzzy file picker that opens `$EDITOR +line` in a Pane | v1 | `@` already needs the search | [Projects placement][29] |
| Content search across files | L1 | `rg` in a Pane covers it | [Projects placement][29] |
| A built-in file viewer, editor or tree; launching GUI editors; downloading files | never | `$EDITOR` in a Pane on the right Environment does the job | [Projects placement][29] |

## Terminals and the TUI

| Feature | Placement | Reason | Source |
| --- | --- | --- | --- |
| Steady-owned persistent Terminals, each in a holder, surviving a Steady restart | v1 | Agents and Terminals must survive upgrades | [ADR 0007](adr/0007-one-holder-process-per-terminal-and-harness-process.md) |
| Plain host panes not owned by Steady | L1 | Steady owns every v1 Terminal | [Map: Stead][14] |
| Stead's own Tabs and Panes, copy mode, quick select, scrollback in `$EDITOR` | v1 | There's no multiplexer integration, so Stead draws them | [ADR 0004](adr/0004-stead-draws-its-own-terminal-tabs-and-panes.md), [Terminals][53] |
| Multiplexer keys: tab by number, move and rename tab, swap and resize panes, configured popup commands | v1 | They came from the pages prototype | [Pages][52] |
| A `stead terminal` CLI (`list`, `open`, `close`, `restart`) so agents can open Terminals the owner sees | v1 | An agent can start a dev server in a Tab the owner can find | [Stead terminals spec][130] |
| Joining a pane into another tab, layout presets, synchronised panes, pane names and the number overlay, moving a tab to another Thread | L1 | They're polish | [Pages][52] |
| Integration with herdr, tmux or zellij | never (out of scope) | Dropped by ADR 0004 | [Terminals][53] |
| Terminal excerpt to the composer; running a code block in a Terminal | L1 | They're polish | [Projects placement][29] |
| Sidebar, global key layer, vim-modal composer, Thread options popup, statusline, harness icons and key remaps in `config.toml` | v1 | The owner shaped them in the views prototype | [Views][37], [Pages][52] |
| Pages for Workflows, PRs, Issues, Usage and Settings | v1 | The prototype decided them | [Pages][52] |
| Themes: the terminal's 16 ANSI colours | v1 | Stead follows the terminal's theme | [Automation placement][30] |
| An optional theme file | L1 | v1 needs none | [Automation placement][30] |
| CSS themes and the agent theme tools | never | A TUI has no CSS | [Automation placement][30] |
| Screen-reader support | L1 | The settings ticket put it under "Later" with no reason given | [Settings][35] |
| Languages other than English | never in v1 | v1 is English only. Nothing is planned | [Settings][35] |
| A welcome wizard on first launch, re-run with `stead welcome`: harness profiles found or missing on PATH, with sign-in through the harness's own TUI (`/login`) in a sign-in Terminal; migrating this machine's harness history with the local T3 store's overlay; choosing Projects or **Project roots** | v1 | The owner wants a guided first run. Remote Environments and phone pairing keep their own commands | [Roadmap gaps][82], [stead core][128] |

## Automation

| Feature | Placement | Reason | Source |
| --- | --- | --- | --- |
| A durable workflow engine with the features the owner's 9 workflows use (steps, try and retry, agent steps with typed output, `ask`, durable `sleep`, pools, `concurrency`, stop/skip/cancel, `onEnd`, `resumeAfter`, start/runs/cancel by key, the Store, `every` and `daily` triggers, title/tags/subject, version pinning, hot reload) | v1 | T3 on docker-host is mostly the workflow engine | [Automation placement][30], [ADR 0010](adr/0010-workflows-are-typescript-on-steads-own-api-run-by-steadys-own-engine.md) |
| Workflows in TypeScript on Stead's own API | v1 | It keeps the owner's 7.6k lines with a one-time port | [ADR 0010](adr/0010-workflows-are-typescript-on-steads-own-api-run-by-steadys-own-engine.md) |
| Exact Effect parity | never | It would tie Stead's API to Effect's unstable modules | [ADR 0010](adr/0010-workflows-are-typescript-on-steads-own-api-run-by-steadys-own-engine.md) |
| Forge primitives: PR wait on checks, PR comment, squash-merge | v1 | Workflows call them hundreds of times a day | [Automation placement][30] |
| A Runs page, `stead workflow …` CLI, `stead workflow test`, and paused and held Runs (no terminal "failed" state) | v1 | They replace `t3 workflow …` | [Workflow format][32], [Pages][52] |
| `invoke` (child runs), generic `wait`/`signal`/`signalAll`, issue- and PR-opened triggers, agent steps on another Environment, the rest of `issues.*`/`pullRequests.*` | L3 | The owner's workflows don't use them | [Automation placement][30] |
| An optional YAML form, a capability sandbox, Standard Schema with npm imports, a step debugger and time-travel | L3 | v1 workflows are trusted, relative-import TypeScript | [Workflow format][32] |
| Inbound webhooks, only as a workflow trigger (HMAC check, dedupe, bring-your-own ingress) | L3 | The owner polls through `gh`. T3's public URLs needed Connect | [Automation placement][30] |
| Scheduled tasks as their own subsystem | never | A scheduled prompt is a small workflow | [Automation placement][30] |
| A `stead schedule` helper that writes such a workflow, with T3's options to steer a busy agent and to archive a run that had nothing to say | L3 | It's sugar | [Automation placement][30], [T3 changes][427] |
| The "Triage an issue" playbook | L5 | It's only useful once Stead has other users | [Automation placement][30] |
| **Needs you**: everything waiting on the owner (asks, approvals and questions) | v1 | 26 asks were waiting on docker-host | [Automation placement][30] |
| A global "workflows disabled" switch and a "busy?" query | v1 | The side-by-side cutover needs them | [Deploy][66] |

## Agent-facing MCP tools

| Feature | Placement | Reason | Source |
| --- | --- | --- | --- |
| `submit_output`, `link` and `unlink` for issues and PRs, `thread_read`, delegation | v1 | They're the tools the owner's agents actually call, and they need to know the calling Thread | [ADR 0012](adr/0012-steadys-mcp-server-is-a-small-caller-bound-tool-set.md), [MCP tool list][433] |
| `send_to_user`: show the user a message exactly as written, before the Turn ends | v1 | Newer Claude models return longer text between tool calls only as a summary, so Stead never receives the rest | [MCP tool list][433] |
| The forge tools (issues, PRs, `ci_logs`, `ci_rerun`), as a group a profile can turn off | L2 | They arrive with the second forge. A PR opened through one is an **Owned pull request** of its Thread | [Agent tools][36], [MCP tool list][433], [v1 details from T3][436] |
| A `tool_search` + `tool_call` proxy | L2, with the forge tools | The v1 tools fit an 8 KB list and are always loaded. Later groups never are, and some harnesses can't defer tools | [MCP tool list][433] |
| A terminal form of the tools (`steady mcp call`) for harnesses that reject the server or never show its tools | L2, when the owner uses such a harness | v1 shows a notice on the Thread instead | [MCP tool list][433] |
| `request_secret`: the owner answers a private card, and the agent gets the path of an owner-only file that lasts 24 hours | v1 | Without it, agents ask for passwords and tokens in chat | [Secret requests][432] |
| `background_wait`, which also marks a command as one the agent is waiting for; a PR-watch tool | L1 | The `stead` CLI covers v1 | [Agent tools][36], [Background work][439] |
| Waking the parent when Delegated threads finish, fail or ask something, and `task_answer` for the question | v1 | Without it, a parent has to poll, and a child's question waits for the owner | [Delegation][431] |
| Listing, searching and messaging other Threads as MCP tools | never | `stead thread …` covers them | [MCP tool list][433] |
| An HTTP MCP endpoint for outside agents (static bearer) | L5 | Outside agents use the `stead` CLI in v1 | [Agent tools][36] |
| T3's control-plane tools (scheduled tasks, workflows, worktrees, environments, projects, MCP config, attachments, HTML, themes, feedback) | never | Agents operate Stead through the `stead` CLI | [Agent tools][36] |
| The MCP Events extension | never | It was a patch on Effect, and nothing consumes Events | [MCP research][23], [Agent tools][36] |
| Each profile keeps its own MCP config, and Steady adds only its own server | v1 | It doesn't disturb the harness's setup | [Automation placement][30] |
| A Steady-managed MCP registry injected per Project; showing a harness's "needs sign-in" notice | L3 | They're unused | [Automation placement][30] |
| The MCP OAuth gateway, starting MCP servers on demand, MCP Apps, Steady as an OAuth authorization server | never | Harnesses start their own MCP servers and sign in to them. Steady's server needs no tokens, because identity comes from the holder | [Automation placement][30], [T3 changes][427] |

## Settings, secrets, usage and diagnostics

| Feature | Placement | Reason | Source |
| --- | --- | --- | --- |
| `steady.toml` per Environment, with Project overrides and profiles; `config.toml` per Device | v1 | v1 means editing every setting from `stead` | [Settings][35] |
| A Settings View generated from the schema; `stead config`; all-or-nothing hot reload | v1 | The file is the only source of truth, whatever writes it (such as `mise dot apply`); Stead has no mise awareness | [Settings][35], [stead core][128] |
| 34 of T3's server keys kept, mostly renamed | v1 | They're the ones Stead's design still needs | [Settings][35] |
| Power and polling knobs, behaviour knobs, Electron and desktop keys, branch-naming modes | never | Their features are gone or fixed | [Settings][35] |
| `usageLimitsShowUsed`, as the Device key `usage.show` (`"left"` or `"used"`; `%` toggles it) | v1 | #52 brought the choice back. Quota shows what's left by default | [Pages][52] |
| T3's 93 per-Device client keys | v1 only as the short `config.toml` list | Everything else is a fixed default | [Views][37], [Pages][52] |
| `keybindings.json` | v1 as `[keys]` in `config.toml` | Any binding can be remapped per context | [Views][37] |
| Managed policy (117 dot-paths) | never | It's a single-owner tool | [Automation placement][30] |
| Restart-only `T3CODE_*` variables | never | No Stead setting needs a restart | [Settings][35] |
| T3's feature flags (`T3CODE_FEATURE_FLAGS`) | never | Stead has no runtime flag mechanism. Unfinished work stays off `main` or behind an ordinary setting | [Roadmap gaps][82] |
| Secrets as `{env}` or `{secret}` references in a 0600 store | v1 | mise-seeded keys keep working | [Settings][35] |
| Saving a Secret request's answer to the secret store, or answering from it | L1 | `stead secret set` and the Settings View cover v1 | [Secret requests][432] |
| Detecting keys pasted into the composer and moving them into private files | L1 | In v1 the agent can request the key instead | [Secret requests][432] |
| Masking a Secret request's value in the Thread log when a command prints it | L1 | Exact matching misses encoded and split values, and short ones match unrelated text | [Secret requests][432] |
| Codex's secret questions: hidden input, and an answer the Thread log doesn't record | L2 | Only native Codex sends them | [Secret requests][432] |
| `op://` references through the `op` CLI | L3 | The owner seeds secrets from env today | [Automation placement][30] |
| Quota per billing provider from harness reports, `agy usage`, and an HTTP source | v1 | The owner switches harnesses on limits | [Automation placement][30] |
| Cost and tokens page (filters, timeline, totals, by type, by model and day) | v1 | The prototype pulled it into v1 | [Pages][52] |
| `stead usage`: quota, tokens and cost from the CLI | L1 | The Usage page covers v1 | [T3 changes][427] |
| Native CLIProxyAPI support, reset-credit redemption, cost-by-speed bar, per-model price overrides, usage retention | L1 | The HTTP source covers CLIProxy in v1 | [Automation placement][30], [Pages][52], [Settings][35] |
| Structured logs, `stead doctor`, holder and process list with kill, keep-awake | v1 | Running an unattended daemon needs them | [Automation placement][30] |
| Warnings for low disk, low memory or an overloaded machine | L1 | A full disk stops the Thread log on an unattended Steady. T3 has had them since before v0.1.16 | [T3 changes][427], [Final changes][435] |
| OTLP export, resource-history charts, storage cleanup | L3 | They're for operating at scale | [Automation placement][30] |
| Deleting old tool calls to save space | L3, only after an ADR | It conflicts with the Thread log being the system of record ([ADR 0006](adr/0006-the-thread-log-is-the-system-of-record.md)) | [T3 changes][427] |
| Masking emails, addresses and keys while sharing the screen | L5 | It goes with the recorded demos | [T3 changes][427] |
| Product telemetry and agent feedback (`t3_feedback`) | never | Nobody collects them | [Automation placement][30] |
| HTML renders written to a file and opened externally | L1 | A TUI can't draw them | [Automation placement][30] |
| Port forwarding to remote dev servers (`stead forward`), opening a `previewUrl` in the system browser | L3 | They're unused today | [Automation placement][30] |

## Browser and devices

L6 gets its own map. These rows record what it starts from ([Final changes][435]).

| Feature | Placement | Reason | Source |
| --- | --- | --- | --- |
| Browser Tabs that belong to a Thread and run on its Environment, local or remote. The owner and agents drive the same Tab, extensions work, and it streams efficiently to the TUI and the web UI | L6 | The owner wants it, but no v1 flow needs it. The likely engine is Chrome for Testing in new headless mode, driven over CDP. Stock Firefox has no live frame stream | [Browser research][429] |
| Browser and device Tabs as new Tab kinds behind a capability flag, with their own requests to open, change and close them | L6 | v1 clients already keep a Tab of an unknown kind and show a placeholder. Live frames keep only the newest, and the prototype checks whether they need a second connection | [Protocol room][438] |
| Browser and device tools for agents, each as a group a profile can turn off | L6 | They're never loaded upfront or approved in advance | [ADR 0012](adr/0012-steadys-mcp-server-is-a-small-caller-bound-tool-set.md) |
| Links that a program in a Terminal opens (such as `gh auth login --web`) going to the Thread's browser | L6 | It needs a browser Tab | [T3 changes][427] |
| Claude in Chrome on by default | L6 | Until then, `--chrome` in a profile's arguments turns it on | [T3 changes][427] |
| Cookie import | L6 decides | It puts the owner's logins in a browser that agents drive | [Final changes][435] |
| Devices (simulators and emulators) | L6 | No requirements are recorded yet. The L6 map gathers them | [Final changes][435] |

## Daemon, remote access and distribution

| Feature | Placement | Reason | Source |
| --- | --- | --- | --- |
| Auto-starting a local Steady, `stead service install`, crash-only restarts, `execve` upgrades | v1 | Agents always run in a Steady | [ADR 0007](adr/0007-one-holder-process-per-terminal-and-harness-process.md), [Process model][27] |
| OOM protection: Steady raises `oom_score_adj` on the harness and Terminal processes it launches, and the `stead service install` unit sets `OOMPolicy=continue` | v1 | It needs no privileges and works in docker-host's container, so the kernel kills an agent before Steady or a holder | [Roadmap gaps][82] |
| `t3 service protect` (sudo-written systemd drop-ins on the user and system slices, `tailscaled` and `sshd`) | never | Stead stays out of system configuration | [Roadmap gaps][82] |
| Self-update (`t3 update`, channels, staged rollback) | never | Upgrades always come from the package manager | [ADR 0016](adr/0016-one-archive-per-target-from-our-own-release-job.md) |
| Installing Steady on another Environment over SSH | never | The bridge prints that machine's install hint instead | [ADR 0016](adr/0016-one-archive-per-target-from-our-own-release-job.md) |
| SSH Routes (`ssh host steady bridge`, with an optional remote command per Route) | v1 | The SSH login is the auth. A custom command reaches a Steady in a container | [ADR 0011](adr/0011-our-own-wire-protocol-shared-rust-and-typescript-clients-and-device-key-pairing.md) |
| A TCP/WebSocket listener (off by default), TLS at the proxy, `HTTPS_PROXY` | v1 | docker-host is reached through Traefik on the tailnet | [Protocol][33] |
| `stead doctor` saying how to put an HTTPS proxy in front of a listener with no TLS, with the exact `tailscale serve --bg` command when Tailscale is installed | v1 | It's a cheap hint for setting TLS up by hand, whatever the proxy | [Roadmap gaps][82] |
| Steady setting up `tailscale serve` itself (T3's `--tailscale-serve`) | L5 | TLS is the fronting proxy's job, and docker-host uses Traefik | [Roadmap gaps][82], [ADR 0011](adr/0011-our-own-wire-protocol-shared-rust-and-typescript-clients-and-device-key-pairing.md) |
| Pairing with Ed25519 Device keys and one-time codes; `stead devices` | v1 | It replaces T3's DPoP sessions | [ADR 0011](adr/0011-our-own-wire-protocol-shared-rust-and-typescript-clients-and-device-key-pairing.md) |
| Scoped Device roles (T3's 18 auth scopes), for example read-only | L5 | v1 has one full-access role. Only someone else's or a shared device needs less. The protocol keeps a role field in the Device record, so adding roles later isn't a breaking change | [Protocol][33], [Roadmap gaps][82] |
| Tailscale identity as an optional auto-pair | L5 | Pairing never relies on it | [Protocol][33] |
| Peer links, cross-Environment delegation, moving a Thread with its worktree to another machine, a cross-Environment logical Project | L5 | It was used once (2026-12-16). When built, a move is run by `stead` talking to both Steady instances | [Projects placement][29] |
| Offering to move Threads off an overloaded machine | L5 | It needs moving Threads first | [T3 changes][427] |
| Load balancing, a remote-only `stead` with no local Steady | never | A local Steady is always there | [Projects placement][29] |
| T3 Connect: relay, guest links, mobile push through T3, public webhook URLs, cloud MCP clients | never (out of scope) | Remote access is SSH or Tailscale only | [Map: Stead][14] |
| Release archives for `aarch64-apple-darwin` and Linux musl (x86_64, aarch64), installed by hand, with mise or from the Homebrew tap; the generic `ghcr.io/soodoh/steady` image | v1 | They cover laptops, VMs, bare metal and containers without assuming any one setup | [ADR 0016](adr/0016-one-archive-per-target-from-our-own-release-job.md) |
| README quickstart and guides in `docs/`: install, service, remote access, Docker, upgrades | v1 | Someone with a different setup from the owner's can install Stead without reading the specs | [ADR 0016](adr/0016-one-archive-per-target-from-our-own-release-job.md) |
| A documentation website on GitHub Pages, built from the same `docs/` guides, with recorded demos | L5 | It matters once Stead has other users. The guides in the repo cover v1 | [ADR 0016](adr/0016-one-archive-per-target-from-our-own-release-job.md) |
| Intel Mac and Windows builds | never, unless someone asks | The owner uses neither | [ADR 0016](adr/0016-one-archive-per-target-from-our-own-release-job.md) |
| Publishing the public library crates to crates.io | L5 | The crate names are taken on crates.io, and the crates matter only to other users | [ADR 0016](adr/0016-one-archive-per-target-from-our-own-release-job.md) |
| Developer ID signing and notarization | only if the ad-hoc signed Notifier check fails | v1 is ad-hoc signed | [ADR 0016](adr/0016-one-archive-per-target-from-our-own-release-job.md) |

## Notifications, phone and desktop apps

| Feature | Placement | Reason | Source |
| --- | --- | --- | --- |
| Native notifications: macOS through `Stead Notifier.app`, Linux through D-Bus. Click focuses or opens the Tab | v1 | The owner relies on them | [Notifications][34] |
| An outbound webhook (ntfy preset), off by default | v1 | A zero-setup fallback to the phone | [Notifications][34] |
| Web UI served by Steady (Needs you, Thread list, conversation, New thread, Pin, Archive and rename, photo and file attachments), installed as a Home Screen app, with Web Push | v1 | Without it, switching off T3 would lose phone access | [ADR 0013](adr/0013-steady-serves-an-optional-web-ui-and-sends-web-push.md), [web UI spec][140] |
| Web UI pages beyond v1: Terminals, diffs, workflow and PR pages, Settings | L1 | v1's web UI covers the phone's daily uses | [Web UI][57] |
| Precise window raising (Ghostty tty matching, iTerm2, kitty) and inline Approve/Deny on desktop notifications | L1 | v1 raises the terminal app as best it can | [Notifications][34] |
| The Linux portal or `org.gtk.Notifications` path (clicks after a restart on GNOME) | L1 | It's a known v1 gap | [Notifications][34] |
| Tauri desktop and mobile apps (the macOS and iPhone app replacements) | L4 | The web UI covers the phone first | [ADR 0013](adr/0013-steady-serves-an-optional-web-ui-and-sends-web-push.md) |
| **Native mobile push** (APNs: buttons on phone and Watch, Live Activities) | L4, with its own ADR | Open questions for that ADR: `direct` against `relay` mode (a relay only if an app is ever published); how notification actions get back to Steady; UnifiedPush or FCM on Android | [Map: Stead][14], [Web UI][57] |
| A thin SwiftUI watchOS app | L4, after native push | The v1 test release checks whether the Watch mirrors Web Push first | [Device test][62] |
| Voice input and read-aloud | L4 | It comes with the Tauri apps, because the microphone is on the client | [Automation placement][30] |
| Sending a recording to a model that accepts audio | L4, with voice | It's part of voice input | [T3 changes][427] |
| Home Screen widgets that agents build, with `stead` commands to manage them; iOS App Intents | L4 | They need a native app. T3's widgets are still behind a flag | [T3 changes][427] |
| SnapShots and custom frontends | never (out of scope) | They're Electron-only | [Map: Stead][14] |

[14]: https://github.com/soodoh/stead/issues/14
[15]: https://github.com/soodoh/stead/issues/15
[23]: https://github.com/soodoh/stead/issues/23
[24]: https://github.com/soodoh/stead/issues/24
[25]: https://github.com/soodoh/stead/issues/25
[27]: https://github.com/soodoh/stead/issues/27
[28]: https://github.com/soodoh/stead/issues/28
[29]: https://github.com/soodoh/stead/issues/29
[30]: https://github.com/soodoh/stead/issues/30
[32]: https://github.com/soodoh/stead/issues/32
[33]: https://github.com/soodoh/stead/issues/33
[34]: https://github.com/soodoh/stead/issues/34
[35]: https://github.com/soodoh/stead/issues/35
[36]: https://github.com/soodoh/stead/issues/36
[37]: https://github.com/soodoh/stead/issues/37
[52]: https://github.com/soodoh/stead/issues/52
[53]: https://github.com/soodoh/stead/issues/53
[57]: https://github.com/soodoh/stead/issues/57
[62]: https://github.com/soodoh/stead/issues/62
[64]: https://github.com/soodoh/stead/issues/64
[66]: https://github.com/soodoh/stead/issues/66
[76]: https://github.com/soodoh/stead/issues/76
[82]: https://github.com/soodoh/stead/issues/82
[128]: https://github.com/soodoh/stead/issues/128
[130]: https://github.com/soodoh/stead/issues/130
[132]: https://github.com/soodoh/stead/issues/132
[140]: https://github.com/soodoh/stead/issues/140
[427]: https://github.com/soodoh/stead/issues/427
[429]: https://github.com/soodoh/stead/issues/429
[431]: https://github.com/soodoh/stead/issues/431
[432]: https://github.com/soodoh/stead/issues/432
[433]: https://github.com/soodoh/stead/issues/433
[434]: https://github.com/soodoh/stead/issues/434
[435]: https://github.com/soodoh/stead/issues/435
[436]: https://github.com/soodoh/stead/issues/436
[438]: https://github.com/soodoh/stead/issues/438
[439]: https://github.com/soodoh/stead/issues/439
[440]: https://github.com/soodoh/stead/issues/440
[441]: https://github.com/soodoh/stead/issues/441
[442]: https://github.com/soodoh/stead/issues/442
[443]: https://github.com/soodoh/stead/issues/443
[444]: https://github.com/soodoh/stead/issues/444
[445]: https://github.com/soodoh/stead/issues/445
[446]: https://github.com/soodoh/stead/issues/446
[447]: https://github.com/soodoh/stead/issues/447
[model-options]: https://github.com/soodoh/stead/issues/97#issuecomment-8128792368
