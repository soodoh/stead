# Migration reads T3 Code's store as a metadata overlay

**Migration** reads T3 Code's local `statev2.sqlite` read-only, but only as a metadata overlay on the harness sessions. Every item still comes from a **Harness**'s own session files, through that harness's session reader. T3 contributes only what it knew about those sessions: titles, Projects, Worktrees, pin and archive state, PR links, and which native sessions and **Subagents** make up one thread. Both of the owner's machines run T3 Code. Their session files hold every session T3 knows about, but they don't say which sessions belong together, and 294 of the 309 Claude project dirs on docker-host are T3 Worktree paths. Without T3, history would come back as hundreds of fragments filed under the wrong Projects.

- **Local only.** Migration reads the harness homes and the T3 store on the machine its **Steady** runs on, and nothing else. The Mac and docker-host each migrate their own history.
- **One Thread per (harness, native session id).** That pair identifies a session, wherever it was found: a default home, a profile home such as T3's agy root, T3's overlay, or a session Steady started itself. A session already attached to a Thread is never imported again. At most, new records are appended to it.
- **T3's lineage shapes Threads.**
  - A T3 thread that spans several native sessions becomes one Thread with those **Harness sessions** in order.
  - A T3 Subagent thread becomes a nested Subagent, never a Thread of its own.
  - A fork that T3 or the harness records becomes a **Fork**, linked at its fork point, with only the items after that point.
  - There's no content matching.
- **T3 wins once.** When T3 knows a session, T3's title and Project win over the harness's own title and the cwd. They're applied only when the Thread is created. Later runs never overwrite them.
- **Tested schemas.** The T3 store reader declares the schema versions it was tested on. For any other version it skips the overlay with a notice, and harness-only Migration still runs.

## Considered Options

- **Stay out of T3's store** (the earlier roadmap's "never"). We rejected it because the Threads would come back fragmented and misfiled, as the context above explains.
- **T3 as a content source too**, reading its own copy of messages and turn items. We rejected it because a second path from records to items would have to match each harness reader's output. When T3 knows a thread but its harness file is gone, for example after Claude's 30-day sweep, Migration skips the thread and reports it as missing content.
- **Re-syncing T3's metadata on every run.** We rejected it because Stead owns a Thread once it exists. A re-sync would undo renames and archives made in Stead while T3 still ran beside it.

## Consequences

- This narrows ADR 0006's rule that Steady reads only harness storage. Steady also reads T3's store, only during Migration and only for metadata.
- T3 Runs and workflow-Run links are not brought across, because Stead has no Run they could refer to. Workflow threads whose Run has ended come in archived.
- At cutover, the agy root under `~/.t3` moves into Steady's home before `~/.t3` is deleted, and its **Harness profile** moves with it.
