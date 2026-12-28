# The Thread log is the system of record

Steady keeps its own full **Thread log** for every **Thread**, written from the live protocol stream as events arrive. Stead shows, searches, forks, rewinds and hands off from this log. A **Harness session** is only what resumes the model's context, and one Thread can go through several of them. Steady reads harness storage in only four cases: catching up after an external writer, such as the harness's own CLI running in a **Terminal**, **Migration**, polling Antigravity (`agy`)'s session files during an active session for **Subagent** child work that `agy` does not stream over ACP, and reading a newly forked Claude session transcript (and, when `forkedFrom` is absent, its parent transcript) once to translate copied anchors on native **Fork**. Migration also reads T3 Code's store, for metadata only ([ADR 0017](0017-migration-reads-t3-codes-store-as-a-metadata-overlay.md)).

## Considered Options

- **Read through to harness storage**, keeping only metadata and the native session id. We rejected it for three reasons. Harness formats are undocumented and change between versions: Claude's JSONL drifts, Antigravity (agy) and Cursor store undocumented protobuf in SQLite, and Amp keeps sessions on its server. A Thread that switches harness would be split across several stores. And harnesses delete their own history, such as Claude's 30-day sweep. Steady already sees every event as it happens, so recording them costs almost nothing.
- **Native session synthesis** on every harness switch, so the harness session alone would carry the whole Thread. We rejected it for v1 because it means writing other harnesses' undocumented formats, and for agy and Cursor those writers only work on specific builds. It is on the roadmap for pairs that can support it, starting with Claude ⇄ pi.

## Consequences

- A switch to a **Harness profile** with a different **Continuation key** starts a new harness session with a **Handoff**, a budgeted digest of the log. Native resume is used only when the key matches.
- Rewind marks items in the log instead of deleting them. A **Harness** deleting its own files costs only native resume, never history.
- The **Handoff** fallback for Fork, Rewind and switching is a deliberate degraded path, not emulation. It does not contradict ADR 0005's rule that Stead hides what a harness can't do and never emulates it, because a Handoff starts a new session seeded from the Thread log instead of faking a native fork or rewind.
- Turns that an external writer adds to a Thread's current harness session must be found and imported per harness, anchored on harness ids such as Claude uuids, pi entry ids and agy step indexes, not byte offsets. Steady doesn't follow an external writer that moves to another session, as Claude's `/clear` and `/branch` do.
- Search is one SQLite FTS5 index over the log. Harness sessions that were never migrated are not searchable.
