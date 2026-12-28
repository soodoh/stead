# Workflows are TypeScript on Stead's own API, run by Steady's own engine

**Workflows** are written in TypeScript against a small API that Stead owns, using plain `async`/`await`. **Steady** runs them in its own durable engine, which lives in Steady's SQLite database and embeds QuickJS-NG. The owner's workflow suite branches, loops and retries around durable calls (asks, **Pools**, agent steps), and only a general-purpose language expresses that clearly. Because the engine shares a database with the **Thread log**, one transaction can cover both. The engine follows T3 Code's design: a **Run** replays from the top and gets back the journaled results of **Steps** it already finished, looked up by name. None of T3's code is copied.

## Considered Options

- **Exact parity with T3's Effect-based API**, so the suite would port unchanged. We rejected it because it ties Steady's public API to Effect's `unstable` modules for good, and nobody has checked that Effect runs on QuickJS. Porting to plain `async`/`await` is mostly mechanical, and the suite has to change anyway to use Steady's **Worktree** API.
- **A declarative YAML state machine with shell-script steps.** We rejected it because the durable calls sit inside loops and conditionals. The YAML would need variables, expressions and loop states, and would turn into a worse programming language. Scripts can't ask or hold a Pool partway through. A YAML form for simple linear workflows may come later, compiled to this API.
- **Starlark, Lua or Rhai**: a full rewrite, with weaker typing.
- **duroxide or durare as the engine.** We rejected them because they look Steps up by position, which conflicts with hot reload. Neither has a global **Store** or Pools that span Steps, and both pin Steady to `sqlx 0.8`'s SQLite.
- **V8 (`deno_core`) or Boa as the JS engine.** V8 adds about 42 MB and an API that changes weekly. Boa is slower and less proven. The engine stays internal, so it can be swapped.

## Consequences

- Workflows are trusted code with host access through the `stead` module (`exec`, `fs`, `fetch`, `path`, `os`, `hash`, `env`). They have no Node built-ins, no npm imports and no sandbox in v1.
- Replay needs determinism, so the engine enforces it. Step names must be unique within a Run. `exec`, `fs` and `fetch` throw outside a Step or `onEnd`. Outside Steps, `Date.now()` and `Math.random()` return journaled values.
- QuickJS only strips types, so Steady type-checks with a pinned TypeScript 7 `tsc` whenever it loads workflows. A version that fails is never activated, and the last good one keeps running.
- Without Effect, `stead` ships its own small schema builder. It types Step results, agent output and Store entries, and gives agents the JSON Schema for their output.
