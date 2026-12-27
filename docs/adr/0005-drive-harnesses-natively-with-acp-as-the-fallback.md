# Drive each harness through its native protocol, with ACP as the fallback

Steady talks to a **Harness** through that harness's richest headless protocol. In v1, Claude Code uses stream-json with the control protocol, and pi uses `--mode rpc`. Every other harness uses the Agent Client Protocol (ACP). A small per-harness flavor covers known quirks; in v1 the only flavor is Antigravity's. Generic ACP offers v2 during `initialize` and falls back to v1, because most agents, Antigravity included, speak only v1.

## Considered Options

- **ACP for every harness**, as Toad and Zed do, reaching Claude through `claude-agent-acp`. That would mean one protocol and one adapter. We rejected it because ACP drops what makes Claude worth driving: steering priority, conversation rewind, effort control and the full list of slash commands. Generic ACP v1 also has no steering or rewind, and can fork a session only as a whole, where the agent offers that.
- **Community Rust SDKs** for Claude and pi (`claude-codes`, `pi-codes`). We rejected them because these protocols are the part most exposed to upstream change, and we need to be able to patch them the same day. We keep our own wire layer in the workspace and use the official `agent-client-protocol` crate for ACP.

## Consequences

- Each native adapter is a large, permanent investment. Native Codex (app-server) and native Copilot (SDK) are on the roadmap, and until they land those harnesses run through ACP.
- Each adapter declares which capabilities it supports, and the live session can narrow them further. Stead hides what a harness can't do and never emulates it: it doesn't fake a harness's behaviour through a workaround, such as steering by interrupting and restarting. For example, pi Threads get no approval UI and no plan mode, because Stead would have to enforce those inside pi's own tools.
- Stead may still give the agent a tool of its own where the harness has none, if the tool does fully what it says. The question tool in the Stead pi extension is one.
- Stead may also pass on an option that the model's provider documents and the harness has no setting for, through the harness's own extension hook. The provider does the work, so nothing is emulated. Fast mode in pi is the one case.
- There is one narrow exception to "never emulates". Stead may write a **Suggested reply** for a harness that has none, by asking a throwaway copy of the **Harness session** with every tool call blocked. The real session is never touched, and nothing is sent unless the user accepts it. pi is the only harness this is planned for, and it's off by default because each suggestion can cost a full-context request.
- Adapters declare the harness versions they've been tested against. Outside that range they warn but still run. Unknown messages are logged, not treated as fatal.
