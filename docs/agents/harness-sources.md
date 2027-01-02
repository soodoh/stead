# Harness sources

Where the code or schema that settles a question about a **Harness** is, and how to run and record one. How each one behaves is in [Harness quirks](harness-quirks.md). Locations and recipes were checked on 2026-12-24 at the versions named. Correct a line that has stopped being true.

## Every harness

- **Read the version you care about**, the fixtures' or the one you're driving. `npm pack <package>@<version>` in a new temporary directory, then `tar xzf *.tgz`, reads a package without installing it.
- **Record with xtask where it can.** The module docs of [`record.rs`](../../xtask/src/record.rs) (`cargo xtask record-harness`, and Claude), [`record/gemini.rs`](../../xtask/src/record/gemini.rs), [`record_acp.rs`](../../xtask/src/record_acp.rs) (`pi-acp` and `claude-agent-acp`), [`record_agy.rs`](../../xtask/src/record_agy.rs), [`record_codex.rs`](../../xtask/src/record_codex.rs), [`record_copilot.rs`](../../xtask/src/record_copilot.rs), [`record_opencode.rs`](../../xtask/src/record_opencode.rs) and [`record_pi.rs`](../../xtask/src/record_pi.rs) say what each one needs. `cargo xtask harness-contract [--harness <name>]` in [`harness_contract.rs`](../../xtask/src/harness_contract.rs) runs live smoke Turns on cheap models against the five recorded Harnesses and is excluded from PR CI.
- **Isolate a run by hand** with a throwaway `HOME`, a cleared environment (`env -i PATH="$PATH" HOME=…`) and a working directory outside every repo. A harness otherwise picks up the user's skills and instructions, and they land in the recording.
- **Scrubber.** A committed fixture must come out of [`scrub.rs`](../../xtask/src/scrub.rs) unchanged. Only the recorders run it, so a fixture made any other way has to be in that form already: ids numbered, and, except in Codex's, Copilot's and Gemini CLI's session files, model-list fixtures, and agy's `.sql` files, timestamps and `_ms` or `Ms` durations blanked. Check with `cargo nextest run -p xtask -E 'test(scrubbed)'`. `committed_fixtures_are_scrubbed` checks the `.jsonl` transcripts (Codex's have their own test), the Claude, Gemini CLI and Copilot session file sets, the model-list fixtures (`claude/<ver>/models.json` and `pi/<ver>/models.json` via test helper `scrub::model_list`, keeping every `models` entry and clocks and comparing parsed JSON so formatting stays as committed), and `agy/<ver>/models.txt` plus `agy/**/*.sql` (via test helper `scrub::plain_text`, keeping placeholder uuids and clocks), and fails on any file under `crates/stead-harness/fixtures/` that is neither checked nor allowlisted (`README.md`, `*.events.jsonl`, `copilot/<ver>/events/*.jsonl`). `scrub::plain_text` does not decode hex blobs in `.sql` files, so scrub blob contents before committing.
- **SQLite in a real home.** A plain read-only open of a WAL database leaves `-wal` and `-shm` files beside it. Open `file:<path>?immutable=1` instead. That skips whatever is still in an existing `-wal`, so to see it, copy the database and its `-wal` to a temporary directory and open the copy.

## Research branches

Some research that tickets cite is not on `main`. `git fetch origin <branch>`, then `git show origin/<branch>:<path>`. Each file is a snapshot, so check the versions it read.

| Branch                                    | Path                                           | Holds                             |
| ----------------------------------------- | ---------------------------------------------- | --------------------------------- |
| `research/harness-protocols-and-sessions` | `research/05-session-search-and-conversion.md` | where and how sessions are stored |
| `research/harness-protocols-and-sessions` | `research/06-harness-control-parity.md`        | control protocols                 |
| `research/harness-agent-quirks`           | `research/428-harness-agent-quirks.md`         | behaviour, with a source per line |

## Claude

- **Types:** npm `@anthropic-ai/claude-agent-sdk`, `sdk.d.ts` for the wire protocol and `sdk-tools.d.ts` for tool inputs and outputs. `claudeCodeVersion` in its `package.json` names the Claude Code version (0.3.348 is 2.1.348).
- **Implementation:** minified JS, and the newest release found readable is 2.1.337. Up to 2.1.112, the last with a `cli.js`, it is in `@anthropic-ai/claude-code`. From 2.1.113 the release is a native binary, `package/claude` in `@anthropic-ai/claude-code-linux-x64@<version>`, with the JS inside as text. This prints the bytes around a string in embedded-JS binaries (`package/claude`) and single-line minified JS (`cli.js`, `sdk.mjs`, files in Gemini's `bundle/`), avoiding slow `grep -o` backtracking:

  ```sh
  python3 -c 'import sys; d=open(sys.argv[1],"rb").read(); q=sys.argv[2].encode(); i=0
  while (i:=d.find(q,i))>=0: print(d[max(0,i-200):i+len(q)+200]); i+=max(1,len(q))' package/claude 'isSidechain:'
  ```

  No release from 2.1.339 to 2.1.358 is readable, 2.1.353 included: its binary holds strings but not the code, and `isSidechain:` matches nothing. The newest readable one is older than the fixtures, so confirm what you find by running.
- **Record:** the recorder drives the `claude` on `PATH` (or the executable passed to `--bin <path>`) and files the fixture under its version, refusing any version outside `ClaudeAdapter::tested_versions()` before creating a scratch directory or launching Claude to record. Since the default `claude` is often newer than `fixtures/claude/` (and mise's `cargo` shim puts mise's active `claude` ahead of a caller-prepended `PATH`), record a tested version with: `cargo xtask record-harness --bin "$(mise where aqua:anthropics/claude-code@<version>)/claude" claude <scenario>`. For `models.json`, run `claude -p --input-format stream-json --output-format stream-json --verbose --no-session-persistence --safe-mode --strict-mcp-config` in a throwaway `HOME`/`CLAUDE_CONFIG_DIR`, send `initialize` (and `get_settings` to verify `applied.model`) on stdin, and scrub `account` and local paths from the answer.
- **No login** (2.1.353): in a throwaway `HOME`, set `ANTHROPIC_BASE_URL` to a local server that answers `POST /v1/messages` with Messages API SSE, and `ANTHROPIC_AUTH_TOKEN` to anything (with `ANTHROPIC_API_KEY` instead, the TUI first asks whether to use it). `claude -p <prompt>` needs no more. The TUI needs a pty, such as Python's `pty.fork`, since without one Claude runs as with `-p`. To get to its input box, write `~/.claude.json`, with the working directory's absolute path for `<cwd>`:

  ```json
  {"hasCompletedOnboarding":true,"hasSeenAutoDefaultNudge":true,"projects":{"<cwd>":{"hasTrustDialogAccepted":true}}}
  ```

  and `~/.claude/settings.json`:

  ```json
  {"permissions":{"allow":["Agent"],"defaultMode":"default"}}
  ```

  In `default` mode an `Agent` call ran without the `allow` rule too. Without `defaultMode`, the TUI is in auto mode, where an `Agent` call stops at "Auto mode can't check actions in this session", allow rule or not: the safety check runs on the server. With `defaultMode` set, `hasSeenAutoDefaultNudge` keeps away a dialog that offers auto mode and takes the first keys typed. The fake server gets more than the request for what you typed: one that names the session, with no tools, can come first, and the last message can have role `system`. So pick each reply by what the request holds, not by its turn. For headless `-p` or `stream-json` runs, `bun scripts/probe-claude.ts` (see `--help`) sets up that home, config and fake SSE server and outputs the captured wire and session files.
- **Generated orders:** after changing `crates/stead-harness/src/claude.rs`, `src/claude/` or the generator in [`claude_orders.rs`](../../crates/stead-harness/tests/claude_orders.rs), run its sweep with a new seed (the command is in the module docs), and report failures that also occur on the merge base as separate issues.

## pi

- **Source:** npm `@earendil-works/pi-coding-agent`, chiefly `dist/modes/rpc/rpc-mode.js` and `dist/core/agent-session.js`. `docs/rpc-commands.md` says `abort` continues queued messages; check [what it really does](harness-quirks.md#pi).
- **Record:** `cargo xtask record-harness pi <scenario>` records the `pi` on `PATH` (or the executable passed to `--bin <path>`) against a scripted model, so it needs no login, and refuses a version outside `PiAdapter::tested_versions()`. Record a version that mise holds with: `cargo xtask record-harness --bin "$(mise where npm:@earendil-works/pi-coding-agent@<version>)/node_modules/.bin/pi" pi <scenario>`. It covers all 15 scenarios in `tests/pi_replay.rs` (listed in [`record_pi.rs`](../../xtask/src/record_pi.rs)). `models.json` is recorded separately from `pi --mode rpc --no-session --no-tools --no-mcp --no-skills --no-prompt-templates --no-context-files` answering `get_available_models` without Stead's extension.
- **No login:** set `HOME` and `PI_CODING_AGENT_DIR` to empty directories. Both, because pi also reads skills from `~/.agents/skills`. Put a `models.json` in the latter that points at a local server streaming Chat Completions, and pass `--offline --provider scripted --model small`. Session files land in its `sessions/`.

  ```json
  {"providers":{"scripted":{"baseUrl":"http://127.0.0.1:<port>/v1","api":"openai-completions","apiKey":"dummy","models":[{"id":"small"}]}}}
  ```

## Codex

- **Source:** `openai/codex` at the tag `rust-v<version>`, under `codex-rs/`. The npm package holds a launcher and a binary.
- **Run:** `npm install @openai/codex@<version>` in a temporary directory, and put its `node_modules/.bin` on `PATH`. Its sandbox can't start on the T3 worker, which has no unprivileged user namespaces.
- **No Codex login:** `CODEX_RECORD_CONFIG` can name a `config.toml` with another provider. It has to speak the Responses API (0.180.0 refuses `wire_api = "chat"`), so `scripted_model.rs` can't answer Codex.

## Gemini CLI

- **Source:** npm `@google/gemini-cli-core`, under `dist/src/`. For its callers in the UI, the `bundle/` of `@google/gemini-cli`.
- **Record:** `cargo xtask record-harness gemini <scenario>` records the `gemini` on `PATH` (or the executable passed to `--bin <path>`). Every scenario but `session` needs no key: a scripted model answers it, and it runs in the UI, which alone has `/rewind` and `/resume`. The module docs of [`record/gemini.rs`](../../xtask/src/record/gemini.rs) have the one command that records a scenario with the fixtures' version, without installing it.
- **Run:** `GEMINI_API_KEY` and `GEMINI_MODEL`. A headless run in a throwaway `HOME` also needs `GEMINI_CLI_TRUST_WORKSPACE=true`.
- **No key** (0.65.0, 0.74.1): point `GOOGLE_GEMINI_BASE_URL` at a fake server that answers `streamGenerateContent` with SSE, set any `GEMINI_API_KEY`, and write `{"security":{"auth":{"selectedType":"gemini-api-key"}}}` to `~/.gemini/settings.json`. Without that file it fails with "Invalid auth method selected".

## opencode

- **Source:** `anomalyco/opencode` at the tag `v<version>`: `https://codeload.github.com/anomalyco/opencode/tar.gz/refs/tags/v<version>`. 1.x is mostly in `packages/opencode/src/`, 2.x's sessions in `packages/core/src/`. The npm packages hold only binaries.
- **Run:** `npm install opencode-ai@<version>`, keeping its install scripts, which put the binary in place. 2.x is `@opencode/cli@<version>`. The model `opencode/big-pickle` needs no account.
- **Endings a real model can't be made to produce:** `serve_scripted` in [`record_opencode.rs`](../../xtask/src/record_opencode.rs) sets up a scripted model.

## Copilot

- **Schemas:** the first run, even `copilot --version`, unpacks `schemas/*.schema.json` into `$HOME/.cache/copilot/pkg/<platform>/<version>/`.
- **Documented types of the session events:** npm `@github/copilot-sdk`, `dist/generated/session-events.d.ts`. It has its own version numbers, and `copilotCliVersion` in its `package.json` names the Copilot version it was built for (1.0.34 is for 1.0.112).
- **Implementation:** the runtime is native code (`prebuilds/*/runtime.node`).
- **No login:** `COPILOT_OFFLINE=true`, throwaway homes and a mock of the OpenAI API. [`record_copilot.rs`](../../xtask/src/record_copilot.rs) sets these up, and [quirks](harness-quirks.md#copilot) says where a `--headless` server takes its provider from.

## agy (Antigravity)

- **Source:** none is public. `google-antigravity/antigravity-cli` on GitHub holds the changelog, a README and examples, and `agy changelog` prints the changes.
- **Record:** `cargo xtask record-harness agy <scenario>` (in [`record_agy.rs`](../../xtask/src/record_agy.rs)) copies the `agy` binary into a scratch directory with `AGY_CLI_DISABLE_AUTO_UPDATE=true` and records `agy acp --process-per-session` offline against a local fake Gemini SSE server with no account or credentials. `1.6.1/` session fixtures are [made up](../../crates/stead-harness/fixtures/agy/README.md); `1.6.4/models.txt` is the piped stdout of `AGY_CLI_DISABLE_AUTO_UPDATE=true ./agy --gemini_dir <home> models` run against a copy of `agy` 1.6.4.
- **Run** (1.6.4): `agy` updates its binary in place, so run a copy of it, even just for `--help` or a flag check. Set `AGY_CLI_DISABLE_AUTO_UPDATE=true` in the command's own environment, since `env -i` drops the machine's setting. Cite the version that the binary you ran prints for `--version`, not the one in the mise path or pin. For example:

  ```sh
  dir=$(mktemp -d)
  cp "$(mise which agy)" "$dir/agy"
  (cd "$dir" && env -i PATH="$PATH" HOME="$(mktemp -d)" AGY_CLI_DISABLE_AUTO_UPDATE=true ./agy --version)
  ```

- **No login** (1.5.31, 1.6.4): in a throwaway `HOME`, write `{"modelProvider":"gemini","auth":{"type":"gemini-api-key"}}` to `.gemini/antigravity-cli/settings.json`, set any `GEMINI_API_KEY`, and point `GOOGLE_GEMINI_BASE_URL` at a local server that answers `streamGenerateContent` with SSE. A request without `tools` only asks for a title.
- **Probe:** to see what `agy acp` sends, `bun scripts/probe-agy.ts` does both of the above: it runs a copy of the `agy` that `mise which agy` names against a fake Gemini server, takes scripted model replies and timed ACP client messages, and prints the version, the wire in both directions and each conversation's `transcript_full.jsonl` (see `--help`). A reply's `to` gives a Subagent its own script, and `{{id:…}}` names its conversation. With no options it runs a prompt with a tool call; `--scenario wake-cancel` and `wake-cancel-stream` send `session/cancel` during a promptless wake, and the `nested-*` scenarios message and stop a Subagent that another Subagent started.

## ACP

- **Schema:** the `agent-client-protocol-schema` crate, in `~/.cargo/registry/src/*/agent-client-protocol-schema-<version>/`, under `src/v1/` and `src/v2/`. Read the version in `Cargo.lock`, since the registry can hold others.
- **How each agent is launched:** the registry, <https://cdn.agentclientprotocol.com/registry/v1/latest/registry.json>, has the arguments and environment of each agent listed there, under `distribution`. FreeHand, fx, and omp aren't listed: FreeHand's `freehand acp` comes from `microsoft/FreeHand` `docs/acp.md` (and `06-harness-control-parity.md` on the research branch above), fx's `fx acp` and `FX_HOME` come from <https://fx.sh/docs/using-fx/acp.md> and <https://fx.sh/docs/configure-fx/configuration.md>, and omp's `omp acp` comes from `can1357/oh-my-pi`. [`catalogue.rs`](../../crates/stead-harness/src/catalogue.rs) holds the ones Stead uses.
- **Docs:** [v2](https://agentclientprotocol.com/protocol/v2/overview), and an [index of every page](https://agentclientprotocol.com/llms.txt).

## libghostty-vt

Not a harness, but its source is just as hard to find. [`stead-vt`'s `Cargo.toml`](../../crates/stead-vt/Cargo.toml) pins a commit of `libghostty-rs`.

- **Rust bindings:** `cargo fetch`, then `~/.cargo/git/checkouts/libghostty-rs-*/<short commit>/crates/`.
- **Zig source:** `mise run ghostty-src` prints the directory of the Ghostty release that the build uses, which holds files such as `src/input/key_encode.zig`. It needs no build. The first run on a machine downloads the release and checks its SHA-256. Every worktree shares that copy, so only read it.
