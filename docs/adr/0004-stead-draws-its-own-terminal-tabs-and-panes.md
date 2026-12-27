# Stead draws its own Terminal tabs and Panes, with no multiplexer integration

A **Terminal** has to run on its **Thread**'s **Environment**, in the Thread's directory, and that Environment can be a remote Steady. A herdr or tmux tab can only start a local shell, so splitting the job between Stead and a **Multiplexer** would leave it unclear which tool does what. So Stead draws every Terminal itself, in each Thread's own **Tabs** and **Panes**:

- The conversation **Tab** holds the conversation and a terminal Pane you can show or hide. By default the Pane opens below the conversation; it can also open beside it, or fill the whole Tab like a zoom. Narrow and phone widths always fill the Tab.
- Terminal **Tabs** split into Panes vertically and horizontally, as tmux does.

A Thread's Tabs and Panes are part of its **Open items**. Steady keeps them, so they come back after a restart and on every **Device**. Stead can still run inside a Multiplexer as a plain program, but that isn't documented or supported in any way.

## Considered Options

- **Integrating with the user's Multiplexer**, which this ADR first recorded. The Multiplexer owned windows, Panes and layout, and a `stead` process in a pane of the Multiplexer was one **View**. Per-multiplexer adapters opened and focused Panes, reported status over OSC 7501 or herdr's socket, and came back through OSC 7577 or herdr's resume hooks. We dropped it because a Multiplexer's own tabs can only start local shells. Every Terminal on a remote Environment, or in a Thread's directory, would have needed a Stead-drawn View anyway, and the adapters only added a second layout that was never synced and could never reach the planned desktop and mobile apps.
- **A general-purpose multiplexer** with arbitrary windows and layouts across Threads and Projects. It is still rejected: Stead's Tabs and Panes exist only within one Thread, never across Threads or Projects.
- **A T3-style drawer** under a fixed conversation, holding every Terminal. The prototype tried it. Terminal tabs with their own Panes worked better for long-lived shells, and the conversation tab's Pane covers the drawer's quick-look use.
- **The conversation as just another Pane** that can sit anywhere in any Tab. The prototype tried this too. We rejected it because fixing the conversation to its own Tab, with one optional Pane, keeps the layout predictable and lets narrow widths fall back to one surface at a time.
- **A Tab for the Harness's own TUI**, which this ADR first planned: Steady would have stopped its headless process, opened the Thread's **Harness session** in that Tab, and caught the **Thread** up when the TUI exited. We dropped it because Stead's own conversation should be good enough. Signing in to a **Harness** still runs its TUI, in a full-screen Terminal outside any Thread.

## Consequences

- `stead` contains a terminal renderer. It draws a Terminal from the holder's libghostty-vt snapshot and then its byte stream ([ADR 0007](0007-one-holder-process-per-terminal-and-harness-process.md)). Copy mode, search, scrollback and selection are Stead's to provide, since no outer Multiplexer does them. Copies reach the system clipboard through the outer terminal with OSC 52.
- In a focused Terminal only Stead's global key layer reaches Stead, as with herdr's keys. Every other key goes to the program, except in copy mode, quick select and resize mode, which take them themselves.
- Running a **Harness**'s own CLI in an ordinary Terminal is an external writer to Steady, which brings the Turns it adds to a Thread's current **Harness session** into the **Thread log** ([ADR 0006](0006-the-thread-log-is-the-system-of-record.md)).
- Nothing remains of the multiplexer integration: no adapters or herdr plugin, no OSC 7501 or 7577, no status reporting to herdr, and no notification de-duplication against it. Steady still strips multiplexer environment variables from what it launches. A notification click focuses Stead's own Tab, then raises the terminal app.
