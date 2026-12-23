# Steady's MCP server is a small, caller-bound tool set, and the `stead` CLI is the agent control plane

T3 makes MCP its whole agent-facing control surface: about 120 tools, served over HTTP to its own agents with per-Thread bearer tokens and to outside agents through OAuth. That many tools forces a `tool_search` proxy for harnesses that can't defer tools. Our agents call only a handful of these tools, so Steady's MCP server, registered as `stead`, stays small. A capability is an MCP tool only when at least one of these holds:

- Steady must know the calling **Thread** for certain;
- it must work in plan mode, or without shell approval;
- the harness should be able to allow or deny it separately;
- it returns images, or opens something for the user to answer.

Everything else, settings included, is the `stead` CLI, which agents operate the same way the user does. Steady sets `STEAD_THREAD` in everything it launches, so a command can name the Thread it came from.

## The v1 tools

| Tool                         | Kind        | Listed to                                 |
| ---------------------------- | ----------- | ----------------------------------------- |
| `submit_output`              | own records | Threads a workflow started                |
| `link`, `unlink`             | own records | every Thread                              |
| `send_to_user`               | own records | Threads the user started, including Forks |
| `request_secret`             | own records | every Thread                              |
| `thread_read`                | read        | every Thread                              |
| `delegate_task`              | write       | every Thread                              |
| `task_status`                | read        | every Thread                              |
| `task_answer`, `task_cancel` | own records | every Thread                              |

- **`link` and `unlink`** take an issue's or a pull request's URL. Steady tells them apart.
- **`send_to_user`** exists because newer Claude models return longer text between tool calls only as a summary, so Steady never receives what the agent wrote. A **Delegated thread** or workflow step doesn't get it, because its parent receives only the final reply or the submitted value.

## Trust

The server reaches each **Harness** as a stdio shim (`steady mcp`) that talks to that harness's own holder ([ADR 0007](0007-one-holder-process-per-terminal-and-harness-process.md)). The holder already knows the calling Thread, so there are no tokens, no OAuth, and no endpoint for agents Steady didn't launch. Every tool is declared as one of three kinds: acting on the caller's own records, a read, or a write. Steady checks each call:

- The caller must be live, not archived.
- Writes are capped at the Thread's approval level and plan mode, so `delegate_task` can never start a Thread with broader approvals than its caller. In plan mode it also refuses `isolation: "worktree"`, which would create a branch and run the setup command.
- Tools that touch only the caller's own records, and reads, work at every level, including plan mode.

The cap stops an agent from escalating by accident. It isn't a wall: an agent that can run shell commands can start a Thread through the CLI, and some harnesses approve shell commands without asking the user, even in plan mode. The harness's own shell approval is the only guard there. Steady doesn't cap commands that carry `STEAD_THREAD`, because an agent can unset it, and the user's own **Terminals** carry it too.

**The harness must let the call through first.** Claude's plan mode refuses a tool that isn't marked read-only, even with an allow rule, and denies a read-only one without an allow rule. So:

- Every v1 tool is annotated `readOnlyHint: true`, `destructiveHint: false` and `openWorldHint: false`. That includes `delegate_task`, whose child is held to the same plan mode. The annotation tells the harness that the call itself changes nothing outside Stead. The kind is what Steady enforces.
- Stead approves its v1 tools in advance, each **by name** and never as a whole server, so that a later tool isn't approved by accident. A deny rule in the user's own profile still wins. Over ACP, Stead answers the approval only where the adapter can reliably recognise the tool, and otherwise the user is asked.

## Listing and limits

- **The v1 tools are loaded upfront** on every harness that allows it, because agents that never load a tool guess its arguments, or ask for secrets in chat.
- **The upfront list stays under 8 KB**, as a budget for the context it costs every session. A test enforces it.
- **A description stays under 4,096 characters**, where Claude cuts it. A list of Harness profiles that doesn't fit ends by naming the CLI command that shows the rest.
- **A result stays under 8 KB.** agy saves larger results of on-demand tools to a file at about 10 KB. A tool that cuts its result says so and can read on from an offset.
- **A call waits at most 2 minutes for Steady to come back**, which is inside agy's 3-minute timeout. Stead raises pi's 60 seconds to 3 minutes to match. The call carries a deadline, and Steady never starts a call whose deadline has passed, so a call reported as failed can't run later.

## Tools that come later

The forge, browser and device tools join the same server, under the same rule and the same three kinds, but each as a **group** that a profile can turn off. They differ from the v1 tools in three ways:

- They're never loaded upfront. A harness that can't defer tools reaches them through a `tool_search` + `tool_call` proxy, which arrives with the first group.
- Only true reads are annotated read-only.
- Their writes are never approved in advance, so the harness's normal approval applies.

## Considered Options

- **T3's per-Thread bearer tokens and an OAuth server for outside agents.** Tokens exist only because T3 serves agents over HTTP outside its normal auth. The holder makes them unnecessary, and Steady as an OAuth server is ruled out. A static-bearer HTTP endpoint for outside agents may come later.
- **Forge tools as `stead pr …` / `stead issue …` commands.** As MCP tools, harness permission rules can allow `pull_request_read` and deny `pull_request_merge`, and a PR created through a tool links itself to its Thread.
- **Tools to list, search and message other Threads.** `stead thread …` already does this, and none of the four conditions holds.
- **Marking `delegate_task` as a write for the harness too.** It would be the literal annotation, but Claude could then never delegate while planning.
- **Native structured output** (Claude `--json-schema`, Codex `outputSchema`) instead of a `submit_output` tool. ACP harnesses such as agy, which run most workflow steps, need the tool anyway, and the engine checks every result regardless. Codex's native output is an optimisation for later.

## Consequences

- A harness that rejects the server, or never asks for its tools, has no Stead tools. In v1 the Thread shows a notice, and a workflow step that needs `submit_output` fails early with the reason. A terminal form of the tools (`steady mcp call`) can follow when the owner uses such a harness.
- Tools marked read-only may be called in parallel, so every handler must be safe to run that way.
- An earlier version of this ADR said that agy truncates tool _lists_ at about 10 KB. The limit is on _results_.
