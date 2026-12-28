# stead

## Commits & checks

- Run `mise install` and then `bun install` once after cloning. `mise.toml` pins rust, zig and bun, and bun's `prepare` script installs the lefthook git hooks.
- Write Conventional Commits (`<type>(<optional-scope>): <description>`) with `feat`, `fix`, `docs`, `style`, `refactor`, `perf`, `test`, `build`, `ci`, `chore`, or `revert`, and optional lowercase kebab-case scopes (e.g. `research`, `vendor-t3`). `commitlint.config.ts` enforces this in the `commit-msg` hook and, for PR titles, in the `PR title` check; squash merges use the PR title as the commit subject. The header is capped at 100 characters; body and footer lines have no limit.
- The `pre-commit` hook runs Biome on staged files and rustfmt on staged `.rs` files, and stages what they reformat. It never rewrites a file that also has unstaged changes: if one needs formatting, it refuses the commit. Run `mise run check` before opening a PR. It runs everything Linux PR CI runs.
- To test one crate, run `mise run test -- -p <crate>`; it builds only the companion binaries that the selected crate's tests launch (`steady`, `stead-fake-harness`, and `stead-size-echo` for `stead-daemon`; those plus `stead` for `stead-cli` or full runs; none for other crates).
- To lint macOS-only code on Linux, run `mise run check:clippy-macos`; add `-p <crate>` for one crate.
- Before the first release (root `package.json` still at `0.0.0`), no change gets a changeset, including Rust crates and generated or protocol-only edits to `packages/client`.
- `main` requires the `CI gate` and `PR title` checks.
- CI tests a PR on macOS only when it touches a path in `os_paths` in `.github/workflows/ci.yml`. Add new code or tests there when their behaviour depends on the operating system, such as processes, sockets, file locks or terminals. If GitHub has no macOS runner for 15 minutes, `CI gate` passes without macOS; a real macOS failure still fails it. `.github/workflows/macos.yml` tests `main` on macOS every night and opens an issue when it fails.

## Agent skills

Skills in `.agents/skills/` (`.claude/skills/` symlinks there) are vendored and pinned in `skills-lock.json`. Put local changes to a skill in `docs/agents/`, never in the skill files.

### Issue tracker

Issues, specs, and wayfinder maps are tracked as GitHub Issues in `soodoh/stead` via the `gh` CLI. See `docs/agents/issue-tracker.md`.

### Triage labels

Default five-role triage vocabulary (`needs-triage`, `needs-info`, `ready-for-agent`, `ready-for-human`, `wontfix`). See `docs/agents/triage-labels.md`.

### Domain docs

Single-context layout (`GLOSSARY.md` and `docs/adr/` at the repo root). See `docs/agents/domain.md`.

### Harness behaviour

Read `docs/agents/harness-quirks.md` (behaviour) and `docs/agents/harness-sources.md` (where the source is and how to record) before you write, change or review code that drives or reads a harness, or record one. Add what you learn about one's behaviour to the first, with how you know it. For work on `stead-vt`, or on `stead-cli`'s terminal input and copy mode, the second also says how to get libghostty-vt's source.

### Automation

Automated coding workflows (`triage`, `to-tickets`, `implement`, `pr-lifecycle`, `sweep`, `retro`, `arch-review`) run on the self-hosted T3 Code server from [`soodoh/dotfiles`](https://github.com/soodoh/dotfiles) (`dotfiles/personal/t3/workflows/`). Unlabeled or `needs-triage` issues are triaged automatically, `ready-for-agent` issues are implemented in isolated worktrees, and PRs are reviewed, then merged automatically (`mergePolicy: "auto"`, intentional). Merge gating is risk-assessed: the reviewer must explicitly assess changes to elevated paths (such as `.github/`, `.agents/`, `.claude/`, `renovate.json`, agent instruction files, and the docs the reviewer grades against, including `GLOSSARY.md`), and hands the PR to a human when a change weakens a guard or widens trust. CODEOWNERS changes, privileged or credential-bearing GitHub workflow or local action changes (except Renovate pin-only bumps), and external authors always wait for the owner in T3's Needs You queue. The full rules live in [`_lib/config.ts`](https://github.com/soodoh/dotfiles/blob/main/dotfiles/personal/t3/workflows/_lib/config.ts). CI builds and tests the code with `mise run check`'s tasks. stead's `verificationChecks` (set in `_lib/config.ts` in soodoh/dotfiles) must run `mise run check` too, and no other application-code issue becomes `ready-for-agent` until it does; otherwise auto-merge ships code the workflows never verified.
