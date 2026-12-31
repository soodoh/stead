# One holder process per Terminal and harness process

**Steady** must be able to crash, restart or upgrade without killing the **Terminals** and **Harness** processes it runs. So Steady owns none of them directly. Each Terminal and each headless harness process gets its own small detached **holder** process: `steady hold`, from the same binary.

What a holder does:

- It owns the PTY or the stdio pipes.
- It reaps the child and keeps the exit status until Steady acknowledges it.
- It keeps reading output the whole time. A PTY holder feeds a libghostty-vt emulator, so a View can attach with a snapshot. A harness holder appends to a durable spool, which Steady consumes from a cursor it commits along with the **Thread log**.
- It relays the harness's links back to Steady, and queues them durably while Steady is away. The only such link is the stdio MCP shim. A harness never talks to Steady directly.

Because of this, Steady is **crash-only**. Every start is a recovery, and an upgrade is an in-place `execve` that keeps Steady's PID and listening socket.

## Considered Options

- **herdr-style handoff.** The old daemon passes PTY fds to its successor over SCM_RIGHTS. We rejected it because it covers planned upgrades only: a crash still kills everything. The successor also can't learn how a child exited, and the handoff doesn't cover pipes.
- **One shared session host** (shpool-style) that holds every PTY and pipe while Steady restarts freely. We rejected it because upgrading or crashing the host kills everything, and it would still need a durable spool and relay.
- **No host, with T3-style recovery.** T3 kills leftover agents and resumes them natively with "continue where you left off". We rejected it because it loses running shells and editors. It also aborts pi turns, since pi stops on stdin EOF and stalls when nobody reads its output. We keep that recovery only for real loss: a reboot, a holder crash, or a Harness process that ended with Subagents running.

## Consequences

- The holder protocol is versioned separately from Steady and changes only additively. Every Steady speaks every holder protocol version shipped since 1.0, because a holder keeps running its old code until its object ends.
- Holders must sit outside Steady's lifecycle.
  - On systemd, each holder runs in its own transient scope with no `PartOf=`, because `setsid` doesn't leave a cgroup.
  - Under launchd, the plist sets `AbandonProcessGroup`.
  - In a container, Steady runs in a restart loop under tini, so a Steady crash never takes down the container. Recreating the container, as an image upgrade does, still ends every holder.
  - `stead stop --all` is the only command that kills every holder. A `holder_kill` request ends one that the user chose.
- Each live object costs one extra process. A Terminal's holder takes a few MB for 10k lines of scrollback.
