# One archive per target, built by our own release job

Each release ships one archive per target that holds `stead`, `steady`, the pinned TypeScript 7 `tsc` with its `lib.*.d.ts` files and the `stead` module's types (`stead.d.ts`) under `libexec/stead/`, and (on macOS) `Stead Notifier.app` under `libexec/stead/`. The archive is built by our own jobs in the changesets Release workflow, not by cargo-dist. The two binaries must always be installed together, because a newer `stead` makes **Steady** re-exec into the `steady` next to it ([ADR 0007](0007-one-holder-process-per-terminal-and-harness-process.md)). Steady also type-checks **Workflows** with a `tsc` that must match it ([ADR 0010](0010-workflows-are-typescript-on-steads-own-api-run-by-steadys-own-engine.md)).

- **Targets:** `aarch64-apple-darwin`, `x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl`. Each is built on a native runner by `mise run dist`, which builds the web UI with bun first. Plain `cargo build` never calls bun, and it embeds a placeholder page when `packages/web/dist` is missing.
- **One version:** the whole workspace takes its version from changesets, and the tag is `vX.Y.Z`. The build jobs `need` the job that creates the GitHub Release as a draft, then upload the archives, `SHA256SUMS` and artifact attestations to it. The release is published once they're all there. The holder and wire protocols keep their own versions.
- **Channels:** unpacking an archive by hand is a supported install. `mise use github:soodoh/stead` and a `soodoh/homebrew-tap` formula use the same archives, and `ghcr.io/soodoh/steady` (amd64 and arm64) copies the same binaries into debian-slim. There's no `curl | sh` installer, no nightly channel and no self-update. `stead` never installs `steady` on a remote.
- **No assumed setup:** Stead and its image know nothing about mise, dotfiles, Docker-in-Docker, a particular proxy or the owner's hosts. The image holds no harnesses and isn't a toolbox. It runs as a non-root user with one volume for its home, and users add tools in a derived image or in that home. The owner's docker-host uses its own toolbox image with Steady installed in it, so it proves nothing about the published image, which has its own acceptance check.
- **libghostty-vt** comes from the `libghostty-vt` crate's `vendored` feature, built with a Zig version that mise pins. We don't keep our own vendored copy.
- **macOS:** binaries are ad-hoc signed only. The first test release must show that the ad-hoc signed `Stead Notifier.app` can post a notification and that clicking it focuses the right View. If it can't, we buy a Developer ID and notarize.

## Considered Options

- **cargo-dist.** We rejected it because it makes one archive and one Homebrew formula per package, so `stead` (from `stead-cli`) and `steady` (from `stead-daemon`) would ship separately. The bun step, Zig, the bundled `tsc` and the Release that changesets creates would all be workarounds. It can't notarize either.
- **Downloading `tsc` the first time workflows load** (pinned by sha256, into the XDG cache). We rejected it because activating a workflow would then need network access. Bundling costs about 11 MB per compressed archive.
- **`ghostty-vt-sys` 0.9.0.** We rejected it because it's maintained by one person for another app and supports only macOS at runtime. It needs Zig on Linux anyway.

## Consequences

- Linux builds and CI need Zig. Renovate bumps the Zig and `tsc` pins.
- Stead's crate names are taken on crates.io ([ADR 0014](0014-workspace-crates-and-the-direction-of-their-dependencies.md)), so neither binary is installed with `cargo install`. Publishing the public library crates to crates.io is on the roadmap.
- Intel Macs and Windows get no builds unless someone asks.
