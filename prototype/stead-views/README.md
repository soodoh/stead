# PROTOTYPE: stead's views and navigation

## Conversation round ([#445](https://github.com/soodoh/stead/issues/445))

Branch `prototype/stead-conversation`, on top of the composer round. The first Thread's conversation replays a scripted Turn in real time. The code is in `src/conv.rs` (drawing and keys), `src/sim.rs` (the script and its clock) and `src/md.rs` (streaming Markdown).

```sh
bun run prototype:conversation              # vim keys
bun run prototype:conversation --emacs
bun run prototype:conversation --bench      # redraw cost of each motion setting
```

The bottom bar is the switcher; click it or use the F-keys. The line above it shows what's written to the terminal, in kB/s.

| Key    | Switches                                                                               |
| ------ | -------------------------------------------------------------------------------------- |
| F6     | scene: a whole Turn (with a steer), Markdown, Subagents, finished                      |
| F10    | pause, play, or replay once it's over                                                  |
| F2     | preset: default, panel, full, zen                                                      |
| F3     | Subagents: rows, cards, hide                                                           |
| F8     | every setting (also `Space a`)                                                         |
| F4     | motion: full, reduced, off                                                             |
| F9     | how the model's text arrives, not a setting: normal, slow, bursts (restarts the scene) |
| F5, F7 | vim or emacs; size: full, 120×40, 80×24, 60×20                                         |

In the conversation (`Esc Esc` from the composer, or a click):

| Key                                           | Does                                                                            |
| --------------------------------------------- | ------------------------------------------------------------------------------- |
| `j` `k`                                       | move between messages, lines of work, calls and cards                           |
| `Enter`, click                                | open or fold a line of work; open a Subagent's own conversation (`h` goes back) |
| `o`                                           | peek at a Subagent in place; elsewhere the same as `Enter`                      |
| `O`                                           | open every finished Turn, or fold them all                                      |
| `/`, `n`                                      | find, newest first, opening whatever hides the match; the next older match      |
| `z`                                           | fold what the cursor is in                                                      |
| `C-u` `C-d` `gg` `G`, wheel                   | scroll; `G` follows the newest again                                            |
| `+` `-`                                       | more or fewer lines of live output                                              |
| `[` `]`                                       | 5 seconds back or on in the script                                              |
| `C-Space g`, or a click on the "running" line | list the running Subagents and background shells                                |

The settings are meant for `config.toml`, the one Device file that replaces `client.toml`, `ui.toml` and `keys.toml`. The prototype only keeps them in memory. A preset isn't a key: choosing one sets the first six.

```toml
[conversation]
thinking = "collapse"   # collapse | show | hide
tools = "group"         # group | list | failed | hide
output = "inline"       # inline | panel | hide
subagents = "rows"      # rows | cards | hide
messages = "show"       # show | hide
finished = "fold"       # fold | keep_messages | open
output_lines = 5
motion = "full"         # full | reduced | off
```

Commit `d673dfa` has the first round, with the A, B and C layouts, side-by-side cards and the activity filter.

While you're scrolled back, nothing that was on screen folds until you return to the bottom. The composer works as in its own round: a message sent now is read at the script's next step, and one sent after the Turn starts a short new Turn.

## Composer round ([#444](https://github.com/soodoh/stead/issues/444))

Branch `prototype/stead-composer`. The composer in this app's Threads is replaced by a new one: a popover, chips, visible Markdown, pending messages and a suggested reply. The code is in `src/comp.rs` (text), `src/compkeys.rs` (keys) and `src/compui.rs` (drawing). `keys.toml` doesn't remap the composer's own keys here.

```sh
bun run prototype:composer              # vim keys
bun run prototype:composer --emacs
```

The bottom bar is the switcher; click it or use the F-keys.

| Key | Switches                                                                                  |
| --- | ----------------------------------------------------------------------------------------- |
| F6  | scene: suggestion, pending, question, usage limit, long Markdown, empty                   |
| F9  | harness: Claude, pi, agy (can't withdraw, never says it read), an ACP agent (can't steer) |
| F8  | next event: the agent reads a message, or the Turn ends                                   |
| F2  | popover: A table, B compact with detail, C grouped without a box                          |
| F3  | pending messages: A rows, B bubbles in the conversation, C one line                       |
| F4  | chips: pill, icon, plain                                                                  |
| F5  | vim or emacs                                                                              |
| F7  | size: full, 120×40, 80×24, 60×20                                                          |

This round takes over the F-keys described below.

Throwaway. Answers [stead's views and navigation](https://github.com/soodoh/stead/issues/37), [stead's own terminals](https://github.com/soodoh/stead/issues/53) and [stead's pages](https://github.com/soodoh/stead/issues/52). Fake Thread data; the Terminals are real local PTYs; nothing talks to a steady. Never merged to `main`.

```sh
bun run prototype:views                                   # vim keys (default)
bun run prototype:views -- --emacs
bun run prototype:views -- --ui prototype/stead-views/examples/ui.statusline.toml
bun run prototype:views -- --keys prototype/stead-views/keys.example.toml
```

Use a Nerd Font 3.5+ terminal: the harness and provider icons are `nf-cod-claude` and friends.

Prototype switches: **F3** page layout, **F4** tab titles, **F10** Conversation icon, **F5** vim/emacs, **F6** phone width, **F7** statusline preset, **F8** where the vim mode shows.

Round 1 (variants A, B, C) is at `fb418b7`; round 2 (A vs T) at `57fbe9b`.

## Round 5: stead's own terminals ([#53](https://github.com/soodoh/stead/issues/53))

Multiplexer integration is gone, and stead draws each Thread's Terminals itself. The Terminals here are **real**: PTYs running your `$SHELL` in the Thread's directory. `vt100` stands in for libghostty-vt, and nothing outlives the prototype (real stead's holder keeps them running). Round 2 (`after the owner's notes`) replaced the T/P/D layouts with this:

- **Conversation tab:** the Conversation plus a terminal pane you toggle with `C-Space t`. **F2** cycles `terminal.panel`:
  - `bottom` (default, herdr/vim's "horizontal");
  - `right`;
  - `full`: the pane takes the whole tab like a zoom, and the toggle flips between it and the Conversation. Narrow and phone widths (F6) always use this.

  `A-s` / `A-v` from the composer open the pane below / beside it.
- **Terminal tabs** (`A-t`): tmux-style splits with `A-v` (right), `A-s` (down) and `A-x` (close). `C-Space z` zooms.
- **Moving:** `A-h/j/k/l` move to the pane in that direction. **F9** cycles `terminal.edge`:
  - `tab` (default): `A-h`/`A-l` at the left/right edge go to the previous/next tab, landing on the nearest pane, so with one pane they behave like herdr's tab keys;
  - `wrap`: `A-h`/`A-l` wrap inside the tab, and `C-Space p`/`C-Space n` switch tabs.

  Up and down only ever move between panes. `C-Space p/n` work in both modes.
- **Threads** take herdr's agent keys, `A-J`/`A-K`. Projects stay on `A-H`/`A-L` (herdr's workspaces), and the next/previous thread that needs you moves to `A-a`/`A-A`.
- **Alt chords are stead's** inside a Terminal, as in herdr. Every other key, including `Esc`, `C-c` and `C-w`, goes to the program. `C-Space C-Space` sends a literal `C-Space`.

Copy mode takes the best-loved parts of tmux, zellij/herdr and WezTerm/kitty:

|                                |                                                                                                                                            |
| ------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------ |
| `C-Space [` or `C-Space Enter` | copy mode (herdr's keys): `h j k l w b e W B E 0 ^ $ gg G H M L C-u C-d C-b C-f`                                                           |
| `v` / `V` / `C-v`              | character / line / block selection; `o` swaps ends; `y` or `Enter` copies (OSC 52) and leaves                                              |
| `/` `?` then `n` `N`           | search, with every match highlighted and a match count; smart case                                                                         |
| `[` / `]`                      | previous / next shell prompt (OSC 133 marks; fish 4 emits them)                                                                            |
| `Y`                            | copy the output of the last command at or above the cursor (kitty's "last command output")                                                 |
| mouse wheel                    | scroll mode (tmux): scrolling back to the bottom leaves it, and typing goes straight to the program                                        |
| drag, double-, triple-click    | select and copy; word; line. Shift bypasses programs that grab the mouse                                                                   |
| `C-Space f`                    | **quick select** (WezTerm/kitty hints): labels on URLs, paths, `file:line`, hashes and IPs; the label copies, the label in capitals pastes |
| `C-Space E`                    | the scrollback in `$EDITOR`, in a tab that closes when the editor quits (herdr/zellij)                                                     |

Also: `Esc Space t` is **Takeover**, which runs the harness TUI in its own tab. `C-\ C-n` goes back to the composer. Tabs and panes, including a hidden Conversation pane, persist in the state file and come back on restart; the shells restart because there is no holder.

## Round 7: the pages ([#52](https://github.com/soodoh/stead/issues/52))

The five pages at the bottom of the sidebar are now real: **Workflows**, **Pull requests**, **Issues**, **Usage** and **Settings**. Open them with a click, or with `Space w` / `Space P` / `Space I` / `Space u` / `Space ,` from the conversation or vim NORMAL. All of them live in `src/pages.rs`.

**F3 switches the page layout**, the question this round asks. Every page is built from the same model (tabs → grouped rows → a detail with keyed actions), so the three layouts can be compared on identical content:

- **A Split**: the list on the left, with the selected row's detail live on the right (lazygit, k9s). Below 110 columns it falls back to B.
- **B Drill**: a full-width table. Enter opens the detail as a page, `J`/`K` step through rows from there, and Esc returns (gh-dash, T3).
- **C Outline** (default from round 8): foldable groups like the sidebar (`z` folds one). Enter expands the detail inline under the row.

On every page, `j`/`k` move, `Tab`/`S-Tab` (or `H`/`L`, `1`–`6`) switch tabs, `h`/`Esc` go back to the sidebar, and the bottom line lists the keys for the selected row. Enter shows the detail, then does the row's main action. Forms take typing, `↑`/`↓`/`Tab` between fields, `←`/`→` on choices, Enter to submit and Esc to cancel.

- **Workflows:**
  - **Runs** are grouped Needs you / Running / Waiting / Finished. A Run's detail has the step timeline (agent steps link their Thread), the ask (`y`/`n`), the error with a source-mapped stack, pools held, and the log. Actions: `t` thread, `R` resume, `U` resume on the newest source, `r` rerun, `c` cancel (with a confirm), `l` logs in `$PAGER`.
  - `s` starts a Run from a form generated from the workflow's input schema. Try a non-number issue to see validation.
  - The other tabs are **Workflows** (files, triggers, next fire, version, recent results, a failing type-check), **Pools** (holders and queue) and **Store** (keys, who wrote them, edit and delete).
- **Pull requests / Issues:** the Project's PRs (Open / Drafts / Recently closed) and issues (grouped by triage label), with checks, review, mergeability, linked Threads, and the workflow run working on each. Actions: `t` thread, `o` browser, `n` new thread (prefilled), `L` link to a thread, and `s` start `implement` for an issue. There's no merge or review.
- **Usage:** one row per billing provider, showing its tightest window. The detail shows every window with a bar, resets, the source, staleness, which profiles bill there, and the Threads and Runs waiting for the reset. `%` flips between left and used, and `r` refreshes.
- **Settings:** the v1 keys from [#35](https://github.com/soodoh/stead/issues/35), grouped by schema section, each showing its effective value and source (default, Environment, project, `· mise`). The detail shows every scope and marks the one that wins.
  - Enter toggles booleans or opens an edit form, which validates ints and durations; secrets are masked.
  - **Project: stead** shows effective values for the Project: `o` overrides a key and `x` clears the override.
  - `@` switches the Environment (docker-host shows a compare-and-swap conflict on the first save; mac-mini is offline and read-only).
  - The other tabs are Harness profiles, Appearance (`ui.toml`), Keys and This Device.

## Round 8: after the owner's notes on round 7

- **C Outline is the default** (F3 still cycles). Group headers are rows: `j`/`k` stop on them and skip the rows of folded groups. Enter or `z` on a header folds or opens it. `z` inside a group folds it and moves the cursor to its header, so another Enter or `z` opens it again. Clicking a header does the same.
- **Run states** follow T3 and the owner's workflows, with no terminal "failed":
  - an uncaught error **pauses** the Run, which retries the step on its `resumeAfter` schedule (shown as `↻ retrying` under Waiting, with the error and the next retry);
  - when the schedule runs out, the Run is **held** in Needs you (`R` resume, `U` on the newest source, `c` cancel);
  - a workflow's own `stop(reason)` gives up on purpose: **stopped**, under Finished, with its reason.
- **Usage → Quota** shows % left by default. `%` flips it to used, here and in the statusline, and it's saved (`usage.show` in `client.toml`; the prototype keeps it in its state file).
- **Usage → Cost & tokens**, after T3's usage dashboard: `p` period (Past 24h / 7 / 30 / 90 days), `m` Cost or Tokens, `f` harness, `e` environment, `b` Model / Day breakdown. It shows the total (an API estimate), each harness's share, a timeline (hourly for 24h, daily otherwise, one braille line per harness), totals tiles, Cost or Tokens by type as one 100% bar, and the breakdown table.

## Round 9: after the owner's notes on round 8

- **Settled** sidebar rows show their harness icon, greyed. `z` folds the sidebar group under the cursor too (from inside a group it folds it and lands on the header).
- **Keybindings:** `?` as a separate View key is gone; `C-Space ?` / `F1` show the keys everywhere.
- **Sidebar:** `A-B` / `C-Space b` (emacs `C-z C-b`) hides and shows it, and an icon at the top left of the main column does the same with a click (`nf-cod-layout_sidebar_left`, `_off` when hidden).
- **Tab titles** come from `[tabs] format` in `ui.toml`, with `{index}`, `{icon}`, `{process}` and `{cwd}`. **F4** cycles the presets: `default` (`{index} {process}`), `compact` (`{icon}`), `icon + name`, and `full`. The process is the Terminal's foreground process (argv0, so `pi` under node reads as pi), checked once a second. A tab with several panes shows each busy pane's icon, as the owner's herdr plugin does. The icon table (`src/procicons.rs`) is the herdr set plus common tools (cargo, go, ruby, databases, file managers, pagers, terraform, gh, nix and more). **F10** cycles the Conversation tab's icon candidates.

## Round 10: after the owner's notes on round 9

- **New thread** (`A-n`, the sidebar entry, or the palette) opens a fuzzy picker, a mix of the owner's sesh popup and T3's project picker:
  - **Projects**, grouped by repository across Environments (T3's `"repository"` grouping): one row per repo with a chip for each Environment, and `←`/`→` picks the Environment;
  - directories under `new_thread.roots` (default `~/Projects`, read for real here), marked when they aren't git repos;
  - **zoxide** (`new_thread.zoxide`, read for real when installed);
  - a pasted URL or `owner/repo` offers a clone into `~/Projects`.

  Choosing one creates a **real, empty Thread**. It sits above Pinned with the draft icon (`nf-md-file_document_edit_outline`) and a yellow "Draft" status, and owns tabs and panes at once (`A-t` works). The first message turns it into a normal Thread.
- **Drafts:** unsent text is kept per Thread. A Thread with unsent text keeps its group but shows the draft icon and "Draft". A settled Thread with a draft stays in Settled, no longer greyed, with the draft icon before its harness icon. When Settled is folded, drafted settled Threads still show under its header. Sending from a settled Thread moves it back to Active.
- **Popups:** a click outside any popup (options, pickers, help, forms, New thread) closes it.
- **C-c / C-d**, as in Claude Code (vim preset): `C-c` leaves INSERT first, then stops a running turn or clears the composer, then shows "Press Ctrl-C again to exit". `C-d` on an empty composer asks the same. In emacs, `C-c` is the leader, so `C-d` on an empty composer and `C-x C-c` quit.
- The sidebar's **Search** is now **Command Palette**. This Device's settings have `sidebar.show_new_thread` and `sidebar.show_palette` (on by default) to hide those two entries.
- The Conversation tab icon is `nf-md-message_text_outline`.

## Round 11: PR and issue detail

- Empty draft Threads get a blank line above them, apart from Needs you.
- **Pull requests:** the detail has **Summary / Timeline / Code** (`v` switches).
  - Summary: the description, the checks (`f` fixes a failing one in the linked Thread), the review, reviewers, labels, mergeability, linked Threads and comments.
  - Timeline: opened, commits, check results, comments and reviews.
  - Code: the files with `+`/`−` counts, viewed ticks (`V`), and the diff (`a` sends a line to a Thread's composer).
  - Actions: `C` comment, `c` check out in a new Thread, `L` link, `r` ready for review (drafts), `X` close or reopen, `o` browser.
- **Issues:** the description, comments (`C` adds one), and `X` close or reopen, besides new thread, implement and link.
- Every PR and issue shows its GitHub URL (`↗ https://github.com/…`). A click opens it (the prototype runs `open`/`xdg-open`; real stead also writes it as an OSC 8 hyperlink so the terminal can open it, even over SSH).

## Round 12: projects, archive, close, conversation copy mode

**Settled is now Archived** everywhere (the old hidden "Archive" is gone; Delete removes a Thread for good).

- **Sidebar:** the empty drafts, then one plain list of active Threads (no group) with pinned ones first and a red pin (`nf-md-pin`), then the **Archived** group. Every section has the same gap. When the list overflows, `↑ N more threads` / `↓ N more threads` mark what's out of sight. Pinning an archived Thread brings it back to Active, and archiving a pinned one unpins it. Sidebar keys: `p` pin, `x` archive or unarchive, `D` close (archive or delete).
- **Projects:** `C-Space s` (or the project pill) lists **All Projects** first, then active projects (with at least one active Thread), then inactive ones, greyed, each alphabetical (case-insensitive). A query ranks by match. `A-H`/`A-L` cycle All Projects and the active ones.
  - Choosing a project returns to the view you last used there, else its most recent active Thread. An inactive project opens a new draft Thread.
  - **All Projects** shows every Thread from every Environment, with its project on the status line.
  - Archiving a project's last active Thread drops you to All Projects.
- **New thread** makes a draft in the current project at once. Only in All Projects does it open the picker. The draft's empty state has chips for the Environment, branch or worktree, and profile and model (click, or `C-o`); terminal tabs work at once.
- **Startup:** in a project's directory, that project, on its most recent active Thread or a new draft. Anywhere else, All Projects, on the last active Thread, or Needs you if there is none. stead never opens on the blank New thread page.
- **Closing a Thread:** `A-x` on the Conversation pane (the key that closes terminal panes), or `D` in the sidebar, asks **Archive** (preselected) or **Delete**. It warns when the agent is still working, when subagents or background shells run, and when Terminals run programs; either choice closes every Terminal and kills those processes. Delete asks again: it's permanent.
- **Archived Threads** keep no Terminals, so opening a terminal tab, split or pane in one moves it back to Active.
- **Conversation copy mode:** `C-Space [` in the Conversation works like a Terminal's copy mode (`h j k l w b 0 ^ $ gg G H M L C-u C-d C-b C-f`, `v`/`V`, `o`, `y` or Enter copies, `/` and `n`/`N` search, `q`). A mouse drag selects and copies on release. The wheel scrolls the same way: up enters a passive scroll mode with the same status bar, and scrolling back to the bottom leaves it.

## Global keys

A global layer works everywhere, even mid-sentence, like herdr's or tmux's own keys around nvim. Inside the thread view, the conversation and composer keep their own modes.

- **vim preset:** Alt chords (herdr/zellij style) plus a `C-Space` prefix (tmux style).
  - Threads: `A-j`/`A-k` next/previous, `A-J`/`A-K` next/previous that needs you, `A-1..9` jump.
  - Also `C-Space l` last thread, `A-w` picker, `A-n` new.
  - Projects: `A-H`/`A-L`, or `C-Space s` to pick.
  - Reserved for terminal tabs: `A-h`/`A-l`, `A-t`, `A-v`/`A-s`/`A-x`, `C-Space z`, `C-Space [`.
- **emacs preset:** Meta is for editing, so the prefix is `C-z` (`C-z n/p/b/c/s`, and `C-z 2/3/0` for splits).
- Unsent text is kept per thread, so switching mid-sentence loses nothing.
- The bottom bar is the global bar: project, this thread's place and tabs, a PREFIX badge, the Needs you count, and the help key.

## Focus

Keys go to one region at a time: **threads** (sidebar), **conversation**, **composer**, or a **page**. Focus shows where it lives: the composer border, a gutter beside the conversation, the sidebar's border.

- While you type, every plain key is text. Only chords (Ctrl/Alt), Enter, Tab, Shift-Tab, Esc and F-keys act.
- **vim:** INSERT → `Esc` → NORMAL, where the composer edits text with `h l w b e 0 $ x dw cw dd cc D C i a I A` and `k`/`j` walk sent-message history.
  - A second `Esc` focuses the conversation: `j`/`k`, `gg`/`G`, `y`/`Y`/`n` for approvals, `o` expands tool calls. `i` returns to the composer.
  - `C-b` toggles the thread list from anywhere, even mid-sentence; `C-w h/j/k` moves between regions.
  - `C-c` stops the turn.
- **emacs:** the composer is modeless (`C-a C-e C-f C-b A-f A-b C-k`). `C-x o` cycles regions and `C-x C-b` opens the thread list.
- **Mouse:** click a thread, the composer, the conversation, a chip under the composer, a header toggle, or a popup row.
- Opening a thread lands in the composer, ready to type.

## Sidebar and projects

- The project pill at the top switches projects across Environments.
- stead starts in the project containing the directory you launch it from. Anywhere else, it opens the last-used project.
- From round 12: empty drafts, then the active Threads (pinned first), then the **Archived** group, which folds with Enter, `z` or a click (the fold sticks) and starts folded, as quiet one-line rows.
- This prototype keeps that state in `~/.local/state/stead-prototype/state.toml`. Delete it freely.

## Thread settings

- `C-o` (or a click on any chip) opens **Thread options**: harness profile, model, effort and mode.
- A **new** thread also picks its project and, optionally, a branch or worktree; the default is the project's main checkout.
- A **running** thread shows where it is working (branch, worktree, other repos it touched) as plain status that follows the agent.
- `Shift-Tab` cycles supervised → accept edits → plan.
- `Space m` picks the model and `Space e` cycles effort (vim NORMAL or the conversation).
- The mode shows under the composer only when it isn't supervised.

## Appearance (`ui.toml`)

- **`[harness.<name>]`**: `icon` (any glyph or text), `color`, `label`. The defaults are icon-only:
  - claude: `nf-cod-claude` in coral;
  - pi: `π` in blue;
  - agy: the Google glyph in blue.
- **`[statusline]`**: `style` (chips, powerline or plain), `separator`, and `lines` (rows of segments).
  - Segments: `model`, `effort`, `mode`, `usage`, `context`, `git`, `env`, `workspace`, `vim`.
  - Each segment can set its own `format` and `color`.
  - `lines = []` hides everything under the composer; the options popup still has it all.
- **`[mode_indicator]`**: `position` (composer-border, composer-prefix, statusline or hidden), plus `text` and `color` for each mode.
- Usage belongs to whoever bills the model. The model chip shows the harness icon; the usage figure shows the billing provider's icon (GitHub for Copilot).

`examples/ui.statusline.toml` rebuilds the owner's pi/claude statusline without a script.

`stead-views --snap "keys #label @x,y …" [--size WxH]` replays keys and clicks headless and prints the labelled frames.
