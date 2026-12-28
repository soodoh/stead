# Workspace crates and the direction of their dependencies

Stead is one Cargo workspace. The client side never links **Steady**'s internals. `stead-cli`, which builds the `stead` binary, depends only on `stead-client`, `stead-protocol` and `stead-vt`, and never on `stead-daemon` (the `steady` binary), `stead-harness`, `stead-holder` or `stead-engine`. When `stead` needs something only Steady has, it asks Steady over the protocol or execs `steady`. For example, `stead workflow test` runs `steady workflow test`, and the Settings View gets the schema of `steady.toml` from Steady. That of the Device's own `config.toml` is `stead-cli`'s. This keeps QuickJS, SQLite and the harness adapters out of the client, and it keeps the client crate fit for a later Tauri app.

`stead-protocol`, `stead-client` and `stead-harness` are public API crates. They follow semver, and their public items are documented. `stead-protocol`, `stead-harness`, `stead-vt` and `stead-engine` depend on no other workspace crate. `cargo xtask check-deps` enforces the allowed edges in CI.

## Considered Options

- **Re-exporting the harness core's events as the wire's Thread log items**, so nothing has to be mapped. We rejected it because it would tie the wire format and the generated TypeScript types to every adapter change, and anyone embedding the harness core would pull in the protocol too. Instead `stead-protocol` owns the **Thread log** item schema, which also covers Steady's own items such as **Handoff** markers and **Rewind** marks, and Steady maps **Harness** events into it.
- **Linking the workflow engine into `stead`** so it could test workflows in process. We rejected it because the client would then carry the daemon.
- **Naming the packages `stead` and `steady`.** Both names are taken on crates.io by unrelated owners, so every package uses the `stead-` prefix, and the two binary crates rename their outputs.

## Consequences

- `cargo install stead` can never install Stead. Distribution has to name the real package or use another installer.
- The harness core never spawns processes. Each adapter produces a launch spec and talks over the async streams the holder provides ([ADR 0007](0007-one-holder-process-per-terminal-and-harness-process.md)), so tests can feed it recorded streams.
- The engine lives outside Steady but shares its transactions ([ADR 0010](0010-workflows-are-typescript-on-steads-own-api-run-by-steadys-own-engine.md)), so Steady passes it a transaction handle rather than letting it own the database.
