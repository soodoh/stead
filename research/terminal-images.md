# Images in terminals: display and clipboard paste

Gathered 2026-12-23 for [#441](https://github.com/soodoh/stead/issues/441), part of [Map: TUI conversation parity with T3](https://github.com/soodoh/stead/issues/440). It reports facts and trade-offs. The decision belongs to [#446](https://github.com/soodoh/stead/issues/446).

**How far to trust it.** Each claim is marked:

- **[Ran]**: I ran it here. The setup is under [What I ran](#what-i-ran).
- **[Read]**: read in a spec, official docs, a changelog or source code.
- **[Inferred]**: my conclusion from things I read.
- **[Unverified]**: I found no primary source, or couldn't test it.

No real terminal window was tested, and the clipboard was never read. So everything about what a terminal draws, or sends on a paste, is at best [Read].

## Short answer

1. **Display works, and Kitty graphics with Unicode placeholders fits Stead best.** An image becomes ordinary text cells, so scrolling, clipping and redrawing are cheap. kitty, Ghostty and iTerm2 3.7.10 support it, and herdr translates it. WezTerm, zellij and tmux do not.
2. **`ratatui-image` is usable but has popup bugs.** It fits our ratatui version and passes our `cargo deny` policy. A popup over an image breaks it in all three pixel protocols, each in a different way.
3. **Clipboard paste works locally on macOS, Wayland and X11.** The usual design is: catch `Ctrl+V`, then read the system clipboard directly. A normal terminal paste carries text only.
4. **Over SSH, a newer protocol can do it: OSC 5522.** kitty and Ghostty 1.4.0 can send clipboard images through the terminal. herdr 0.9.5 blocks it, and crossterm can't parse it.
5. **Claude's limit is smaller than Stead's 10 MiB upload cap.** Claude allows 10 MB per image _after_ base64, which is about 7.5 MB of file.

## 1. Display

### 1.1 The protocols

| Protocol                                              | How it works                                                                                                       | Redraw cost | Main catch                                           |
| ----------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------ | ----------- | ---------------------------------------------------- |
| [Kitty, direct placement][kitty-gfx]                  | Send the image once with an ID, then place it at the cursor                                                        | Small       | The app must move, crop and delete placements itself |
| [Kitty, Unicode placeholders][kitty-ph] (kitty 0.28+) | Send once, then print `U+10EEEE` cells. The colour holds the image ID, and combining marks hold the row and column | Small       | Fewer terminals support it                           |
| [iTerm2 inline images][iterm-img] (OSC 1337)          | Send the whole file each time it's drawn                                                                           | Full image  | No image IDs, so nothing is reused                   |
| Sixel                                                 | Send pixels each time it's drawn                                                                                   | Full image  | Palette-based, with on/off transparency              |
| Half-blocks                                           | `▀` and `▄` with two colours per cell                                                                              | Plain text  | Very coarse, but works anywhere with colour          |

[Read] The Kitty spec says placeholders suit "any host application that supports Unicode", because the image moves when the text moves. Real images shown this way are deleted or moved only by changing the text.

[Read] Terminals cap stored image data. kitty and Ghostty both allow 320 MB per screen, and drop the oldest images first ([kitty][kitty-gfx], [Ghostty config][ghostty-config]). The client should delete images it no longer needs.

### 1.2 Terminals

All [Read].

| Terminal       | Kitty direct       | Kitty placeholders           | iTerm2                           | Sixel              | Source                                                                                                             |
| -------------- | ------------------ | ---------------------------- | -------------------------------- | ------------------ | ------------------------------------------------------------------------------------------------------------------ |
| kitty          | Yes                | Yes                          | No                               | No                 | [spec][kitty-gfx]                                                                                                  |
| Ghostty 1.4.0  | Yes                | Yes                          | No (`File` is parsed, not drawn) | No                 | [release notes][ghostty-140], [placeholders][ghostty-uni], [OSC 1337][ghostty-1337]                                |
| WezTerm        | Yes, on by default | No                           | Yes                              | Experimental       | [features][wez-feat], [ratatui-image notes][ri-readme]                                                             |
| iTerm2 3.7.10  | Yes                | Yes, fixed in the 3.7 series | Yes                              | Yes                | [images doc][iterm-img], [downloads changelog][iterm-dl], [yazi table][yazi-drivers]                               |
| foot           | No                 | No                           | No                               | Yes, on by default | [README][foot-readme], [foot.ini][foot-ini]                                                                        |
| Alacritty      | No                 | No                           | No                               | No                 | [#910][ala-910] and [PR #4763][ala-4763] are both open                                                             |
| Apple Terminal | No                 | No                           | No                               | No                 | No Apple statement found. [yazi][yazi-drivers] and [Codex][codex-images] both treat it as having no image protocol |

- WezTerm's last stable release is from 2024-02, so its users are on old stable or nightly builds.
- `ratatui-image` still refuses Kitty graphics in iTerm2 and uses the iTerm2 protocol there. Its reason ("no unicode placeholders") is out of date for 3.7.10 [Inferred].

### 1.3 Detecting support

- **Kitty:** send a 1×1 query (`a=q`), then a device-attributes request (`CSI c`). If only the second is answered, there's no support ([spec][kitty-gfx]). [Read]
- **Placeholders:** kitty 0.50 added a feature query (`a=q,e=T,U=1`). It can't be relied on alone: herdr 0.9.5 answered it with `EINVAL: dimensions required` although it does support placeholders. [Ran]
- **Terminal name:** `CSI > q` (XTVERSION). `ratatui-image` uses this to exclude terminals that answer the Kitty query but lack placeholders: WezTerm, Konsole, contour, iTerm2 and Zellij ([picker.rs][ri-picker]). [Read]
- **Sixel:** attribute `4` in the `CSI c` reply. **iTerm2:** a reply to `OSC 1337;ReportCellSize`. **Cell size in pixels:** `CSI 16 t`. [Read]
- **Environment variables** are what pi and Codex use ([pi][pi-img], [Codex][codex-images]). They leak through multiplexers. pi checks for herdr first for this reason. [Read]

Queries read standard input, so they must finish before crossterm starts reading events. Stead already makes one such query in [`terminal_io.rs`](https://github.com/soodoh/stead/blob/333de80/crates/stead-cli/src/terminal_io.rs) (`supports_keyboard_enhancement`), and #130 plans colour queries.

### 1.4 Multiplexers and SSH

| Where                          | What happens                                                                                                                                                                                                                             |
| ------------------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **herdr 0.9.5**                | Kitty graphics are on by default ([docs][herdr-gfx]). It turned placeholders into cropped direct placements for the outer terminal. [Ran] It crops images around its own popups. No sixel or iTerm2 images were reported in its replies. |
| **tmux 3.8a** (latest release) | Drops Kitty graphics unless wrapped in passthrough, which is off by default ([option][tmux-opt]). With passthrough on, placeholders work because tmux treats them as text. Sixel needs a build flag. [Read]                              |
| **tmux 3.9** (unreleased)      | Will handle Kitty graphics itself ([CHANGES][tmux-changes]). I found no placeholder support in its [image-kitty.c][tmux-kitty]. [Read]                                                                                                   |
| **zellij 0.45+**               | Kitty direct placement works, but it rejects placeholders: "unicode placeholders are not supported" ([parser.rs][zellij-parser]). Sixel works if the outer terminal has it. [Read]                                                       |
| **SSH**                        | Escape codes pass through, so display works. The image must be sent inline as base64, because file and shared-memory transfer need a shared machine ([spec][kitty-remote]). [Read]                                                       |

`ratatui-image` runs `tmux set -p allow-passthrough on` by itself when it detects tmux ([picker.rs][ri-picker]). That changes a user's tmux pane setting. [Read]

## 2. Fit with Stead

Stead redraws every 100 ms tick and on every event ([`tui.rs`](https://github.com/soodoh/stead/blob/333de80/crates/stead-cli/src/tui.rs)). ratatui sends only the cells that changed.

### 2.1 Redraw and scroll cost

[Ran] Bytes sent for a 40×10-cell image (400×200 pixels), with `ratatui-image` 13.0.0-rc.3:

| Step                  | Half-blocks | Kitty   | Sixel       | iTerm2      |
| --------------------- | ----------- | ------- | ----------- | ----------- |
| First draw            | 15,180      | 429,870 | 327,227     | 259,995     |
| Another line changes  | 33          | 74      | 33          | 33          |
| **Scroll by one row** | 15,200      | **409** | **327,254** | **260,022** |
| Popup opens           | 172         | 172     | 172         | 172         |
| Popup closes          | 2,324       | 311     | 25 (bug)    | 25 (bug)    |

A still image costs nothing on any protocol. Scrolling is what separates them: sixel and iTerm2 resend the image for every row, which is worst over SSH.

### 2.2 Clipping

- `SlicedImage` handles an image cut off at the top or bottom, which is what a conversation needs. `GridImage` (13.0 only) also handles the sides ([README][ri-readme]). [Read]
- Plain `Image` draws nothing if it doesn't fit, unless clipping is allowed. [Read]
- [Issue #57][ri-57]: a sixel on the terminal's last line makes the screen scroll. Stead's status line sits there, which avoids it. [Inferred]

### 2.3 Popups

This is the weakest part of `ratatui-image`:

- **Sixel and iTerm2:** after a popup closes, the covered part isn't repainted. The library marks those cells "skip", so ratatui sends nothing (the 25 bytes above). [Ran] On a real screen, the popup's text should remain [Inferred]. A fix is to force a redraw when a popup closes.
- **Kitty, right of a popup:** only the first cell in each row carries a position, and the rest count from their left neighbour. A popup breaks that chain. In herdr 0.9.5, cells to its right either vanished (IDs above 24 bits) or showed the wrong part of the image (smaller IDs). [Ran] The library picks random 32-bit IDs, so vanishing is the usual result. kitty and Ghostty apply the same rule in source ([kitty][kitty-screen], [Ghostty][ghostty-uni]). [Read]
- **Kitty, first draw under a popup:** the image data travels in the top-left cell and is sent once. If a popup covers that cell on the first draw, the data is never sent, and the image stayed missing after the popup closed. [Ran]

Writing the position into every placeholder cell fixes the second problem: in the same herdr test, the cells right of the popup then showed the correct part. [Ran] Stead could do that in its own small encoder, or by patching cells after drawing. Sending the image data outside the cell buffer would fix the third. [Inferred]

I found no upstream issue for these when searching for "popup", "overlay" and "diacritic".

### 2.4 Snapshot tests

[Ran] with `TestBackend`:

- **Half-blocks** snapshot cleanly as `▀▄` text. Colours aren't in the text output.
- **Kitty** puts the whole base64 image into the first snapshot: 428,156 characters for a 6×2-cell image, because `Kitty::new` doesn't resize what it's given. The second draw is 81 characters.
- `Picker::halfblocks()` needs no terminal, so tests can use it. A text placeholder is simpler still.

### 2.5 CPU cost

[Ran] on this Mac, release build, one run each, for a synthetic 3024×1964 image:

| Step                           | Time              |
| ------------------------------ | ----------------- |
| Decode PNG                     | 6 ms              |
| Resize to 739×480              | 37 ms             |
| Encode: Kitty / iTerm2 / sixel | 0.4 / 1.8 / 13 ms |

Real photos will decode more slowly. Decode and resize belong off the UI thread, which the library's README also says.

### 2.6 Other cases to handle

- Entering the alternate screen clears its images ([spec][kitty-gfx]). After opening `$EDITOR` and returning, images must be sent again. [Read]
- A font-size change alters the cell size in pixels, so sixel and iTerm2 images need encoding again. [Inferred]

## 3. Libraries

| Option                              | Licence | State                   | Notes                                                                                       |
| ----------------------------------- | ------- | ----------------------- | ------------------------------------------------------------------------------------------- |
| [`ratatui-image`][ri-readme] 12.0.0 | MIT     | Stable, 2026-12-04      | Owned by the ratatui organisation. Needs ratatui 0.30.1+; Stead has 0.30.2                  |
| `ratatui-image` 13.0.0-rc.3         | MIT     | Pre-release, 2026-12-19 | Four pre-releases in 12 days, with breaking changes. Adds `delete_sequence` and `GridImage` |
| [`viuer`][viuer] 0.15.0             | MIT     | Active                  | Prints an image to standard output. It isn't a ratatui widget                               |
| [yazi's adapter][yazi-drivers]      | MIT     | Active                  | Tied to yazi                                                                                |
| Own encoder                         | n/a     | n/a                     | Codex, pi, herdr and zellij all wrote their own                                             |

- **Default features must be off.** The default `chafa-dyn` feature links the C library libchafa at run time, which breaks our static musl builds. Use `default-features = false, features = ["crossterm"]`. [Read]
- **`cargo deny` passes.** A test crate with `ratatui-image` (12.0.0, then 13.0.0-rc.3), `image` and `arboard` passed our `deny.toml` for licences, bans, sources and advisories. [Ran]
- **Size:** with the image formats I enabled, `ratatui-image` adds about 52 crates to `stead-cli` on macOS, and `arboard` about 34. About 27 are shared, mostly through `image`. [Ran]

**Two shapes for an own encoder:**

- **Placeholders** (as above): simple, since ratatui owns the cells. Terminals: kitty, Ghostty, iTerm2 3.7.10, herdr, and tmux with passthrough.
- **Direct placements**, tracked outside ratatui's buffer, as [Codex does][codex-transcript]: also reaches WezTerm, zellij and tmux 3.9, but Stead must crop around popups and delete stale placements itself.

**Prior art:** Claude Code shows image thumbnails in its full-screen transcript in Ghostty and kitty (2.1.353) and in iTerm2 3.7.9+ (2.1.354), but not in tmux ([changelog][cc-changelog]). pi draws Kitty and iTerm2 images, and turns images off in tmux ([source][pi-img]). [Read]

## 4. Clipboard paste

### 4.1 What the terminal sends

Bracketed paste carries text only. With just an image on the clipboard:

| Terminal             | On its paste key                                                                     | Source                                                               |
| -------------------- | ------------------------------------------------------------------------------------ | -------------------------------------------------------------------- |
| kitty                | Nothing                                                                              | [`paste_from_clipboard`][kitty-boss]: pastes only `if text`          |
| Ghostty 1.4.0, macOS | No paste. The binding is "performable", so `Cmd+V` is passed to the program as a key | [Config.zig][ghostty-config], [App.swift][ghostty-app]               |
| iTerm2               | Something Claude Code can detect, since its docs list `Cmd+V (iTerm2)` for images    | [Claude Code docs][cc-interactive]; the exact bytes are [Unverified] |
| Others               | [Unverified]                                                                         |                                                                      |

- Some setups send an **empty bracketed paste**. Codex and `herdr --remote` both treat that as "try the clipboard" ([Codex][codex-clip], [herdr changelog][herdr-changelog]). crossterm reports it as `Paste("")`. [Ran] Stead inserts that as empty text today.
- `Cmd+V` reaches a program only with the Kitty keyboard protocol on. Stead turns that on, and crossterm parses the sequence as `v` with SUPER. [Ran] Whether Ghostty, or herdr inside it, really sends it is [Unverified].
- `Ctrl+V` reaches programs as a normal key, so every tool below uses it. In a vim-style composer it also means visual-block mode. Claude Code dropped that vim command and kept image paste ([docs][cc-interactive]).

### 4.2 How other TUIs read it

All [Read].

| Tool                 | macOS                                                   | Wayland                               | X11                      | Then                                                                             |
| -------------------- | ------------------------------------------------------- | ------------------------------------- | ------------------------ | -------------------------------------------------------------------------------- |
| [Codex][codex-paste] | `NSPasteboard` directly for PNG or JPEG, then `arboard` | `arboard` with `wayland-data-control` | `arboard`                | Saves a temporary PNG and attaches it. Copied files come before bitmaps          |
| [pi][pi-clip]        | Own native add-on                                       | `wl-paste`                            | `xclip`, then the add-on | Saves a temporary file and inserts its path                                      |
| Claude Code          | Not public                                              | Needs `wl-clipboard`                  | Needs `xclip`            | Inserts an `[Image #N]` chip ([docs][cc-interactive], [changelog][cc-changelog]) |
| [herdr][herdr-mac]   | `osascript`                                             | `wl-paste`                            | `xclip`                  | Saves a temporary file and pastes its path (remote sessions only)                |

### 4.3 Reading it from Rust

| Approach                                            | For                                            | Against                                                                                                                                                         |
| --------------------------------------------------- | ---------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| [`arboard`][arboard] 3.7.0 (MIT OR Apache-2.0)      | One API for all three. Also lists copied files | On macOS it reads only TIFF, so a PNG is converted and must be encoded again. Codex added its own code to avoid this. Returns raw pixels, not the original file |
| `NSPasteboard` through `objc2`                      | Original PNG or JPEG bytes                     | macOS only, and uses `unsafe`                                                                                                                                   |
| `osascript`, `wl-paste`, `xclip`                    | No new crates. Original bytes on Linux         | The Linux tools must be installed. A hung clipboard owner needs a timeout                                                                                       |
| [`wl-clipboard-rs`][wlcr] 0.9.5 (MIT OR Apache-2.0) | Original bytes, any type                       | Wayland only                                                                                                                                                    |

- `arboard` and `wl-clipboard-rs` need a compositor with a data-control protocol. Without one, `arboard` needs XWayland ([README][arboard]). Which compositors lack it is [Unverified].
- pi warns against falling back from an _empty_ Wayland clipboard to X11, because X11 may hold an old image ([source][pi-clip]).

### 4.4 When `stead` runs over SSH

First, a distinction. If `stead` runs on the laptop and talks to a remote Steady, the clipboard is local. The paste works, and the file is uploaded. The problem exists only when `stead` itself runs on the remote machine.

| Way                               | Works with                                       | Catch                                                                                                                   |
| --------------------------------- | ------------------------------------------------ | ----------------------------------------------------------------------------------------------------------------------- |
| **OSC 5522** ([spec][kitty-clip]) | kitty (paste events since 0.44.1), Ghostty 1.4.0 | Needs an input parser. Blocked by herdr 0.9.5                                                                           |
| **`herdr --remote`**              | Any terminal herdr runs in                       | It copies the image across and pastes the remote path, so Stead only has to accept a pasted path ([docs][herdr-remote]) |
| **OSC 52**                        | Many terminals                                   | Text only                                                                                                               |
| **Copy the file, paste its path** | Everything                                       | Manual. Claude Code shows this advice ([changelog][cc-changelog], 2.1.314)                                              |

**OSC 5522 in more detail** [Read]:

- With mode 5522 on, a paste sends a list of types plus a one-time password. The program then asks for `image/png` and gets it in 4 KiB chunks. With the password, there's no permission prompt.
- It changes **every** paste, text included, so Stead would have to fetch text this way too.
- Without a paste event, reading the clipboard prompts the user by default in both terminals.
- Support is checked with `CSI ? 5522 $ p`.
- [yazi][yazi-clip] implements it in Rust, with its own terminal parser.
- I found no mention of 5522 in the source of WezTerm, foot, Alacritty or tmux, and only an unrelated PR number in zellij.

**Two obstacles** [Ran]:

- **crossterm 0.29 can't parse it.** One short event became 47 key presses. The same parser code is on its main branch. Stead would need a patched crossterm, which ADR 0015 allows for, or its own parser. Turning on the mode without that would type garbage into the composer.
- **herdr 0.9.5 blocks it.** It reported mode 5522 as unsupported (`0`) and answered a clipboard read with `EPERM`.

### 4.5 Dropped files

[Read] A drop arrives as pasted text, and each terminal writes the path differently:

- **Ghostty on macOS:** backslash-escaped, several files separated by spaces ([source][ghostty-pasteboard], also used for a file copied in Finder).
- **kitty:** one path per line. It adds quotes only at a shell prompt, so spaces are unescaped ([window.py][kitty-window]).
- **Codex** accepts `file://` URLs, quoted paths, shell-escaped paths and raw paths ([source][codex-paste]).
- **Claude Code** has fixed bugs here worth avoiding: names with apostrophes, and text that merely mentions an image path being turned into an attachment ([changelog][cc-changelog]).
- macOS screenshot names contain a narrow no-break space (U+202F) before AM/PM, which pi handles specially ([path-utils.ts][pi-path]).

A dropped path refers to the machine with the terminal, so over SSH it points at nothing. kitty's [drag-and-drop protocol][kitty-dnd] (OSC 72) can transfer the file; [iTerm2][iterm-codes] supports it too. herdr transfers dropped image files in remote sessions.

## 5. Limits

All [Read].

| Target                                                     | Formats                                                 | Size                                                                                                  | Dimensions                                                          | Count                                       |
| ---------------------------------------------------------- | ------------------------------------------------------- | ----------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------- | ------------------------------------------- |
| **Claude API** ([vision][vision])                          | JPEG, PNG, GIF (first frame), WebP                      | 10 MB base64 per image, so about 7.5 MB of file. Bedrock: 5 MB base64. Request: 128 MB                | 8000×8000. Over 20 images in a request: keep each side within 3,000 | 600 per request, or 100 with a 200k context |
| **Claude Code**                                            | Same                                                    | Shrinks large images itself ([changelog][cc-changelog]). It refuses to _read_ image files over 128 MB | Same                                                                | Same                                        |
| **pi** ([image-process][pi-proc], [resize][pi-resize])     | Same four sent as they are. Others are converted to PNG | Shrinks to 4.5 MiB of base64 by default                                                               | Shrinks to 2000×2000 by default                                     | None stated                                 |
| **ACP** ([content][acp-content], [capabilities][acp-init]) | Any `mimeType`; the spec lists none as required         | None stated                                                                                           | None stated                                                         | None stated                                 |

- **Claude resolution:** images are scaled to 2,576 pixels on the long side (Claude 4.7 and later) or 1,568 (older). Anything larger adds upload time and no detail.
- **pi over RPC:** `prompt`, `steer` and `follow_up` all take `images`. It resizes these too, and replaces a bad image with a note instead of failing.
- **ACP:** an agent must announce the `image` capability, which is off by default. Without it, a client can send only text and links (`resource_link`). Each agent sets its own limits.
- **PDFs** on the Claude API: 600 pages, or 100 below a 1M context ([docs][pdf]).
- **Clipboard formats that need converting:** TIFF (macOS) and BMP. HEIC isn't accepted by Claude either.

**Against Stead's plan:** #446 cites a 10 MiB `attachment_upload` cap. A 7.5–10 MiB image would pass it and then exceed Claude's API limit unless something shrinks it. Claude Code does shrink images, but I didn't test that path. In base64, 10 MiB becomes 13.3 MiB, which fits the protocol's 16 MiB frame. T3 also uses 10 MiB per image, and resizes oversized photos ([composer.md][t3-composer]).

## 6. Effect on the map's settled decisions

- **Clipboard image paste in M2: nothing contradicts it** for a local `stead`. Paste into a `stead` running over SSH is a separate, larger job (OSC 5522). M2 needs a clear message there instead.
- **Inline display in L1, with a text placeholder until then: nothing contradicts it.**
- **ADR 0015** already allows patching crossterm. OSC 5522 would be a new reason to.
- **Already out of step with the map:** `docs/roadmap.md` lists clipboard image paste as L1, and #128 still has `/attach`. The map plans to amend both.

## Trade-offs for #446

| Question                  | Options                                                                                                                                                                                                                         |
| ------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Which protocols in L1?    | **Placeholders only:** covers Ghostty, kitty, iTerm2 3.7.10 and herdr, with the least code. **Add half-blocks:** something everywhere, but coarse. **Add sixel or iTerm2:** foot and WezTerm, at a full resend per scrolled row |
| Library or own encoder?   | **`ratatui-image`:** detection and slicing done, but needs popup workarounds. **Own placeholder encoder:** small, and avoids the popup bugs, but detection is ours                                                              |
| Which paste triggers?     | `Ctrl+V` works everywhere. `Cmd+V` as a key and an empty paste cost little to accept as well                                                                                                                                    |
| `arboard` or native code? | `arboard` is one dependency, but re-encodes on macOS. Native code keeps the original bytes                                                                                                                                      |
| Who shrinks images?       | Stead (predictable, works for ACP) or the harness (Claude Code and pi do it already)                                                                                                                                            |

## Unverified

- What any real terminal draws, including the popup bugs outside herdr.
- What each terminal sends on paste with only an image on the clipboard, beyond kitty's and Ghostty's source.
- Reading a real clipboard with `arboard`, on any platform.
- OSC 5522 against a real kitty or Ghostty, and through SSH.
- Behaviour in tmux and zellij, neither of which is installed here.
- Apple Terminal's lack of image support, from Apple itself.
- Image limits of individual ACP agents.

## What I ran

On macOS 27.2.1, in a temporary directory outside the repo:

- **Drawing costs and snapshots:** a small Rust program with ratatui 0.30.2 and `ratatui-image` 13.0.0-rc.3, using `CrosstermBackend` into memory and `TestBackend`.
- **Licences:** `cargo-deny` 0.22.3 with this repo's `deny.toml`.
- **crossterm 0.29:** a program in a pseudo-terminal, fed raw bytes for an OSC 5522 event, an empty paste, `Cmd+V` and `Ctrl+V`.
- **herdr 0.9.5:** a separate server with its own home, config and socket. A script inside a pane sent queries and placeholder images. A second script played the outer terminal, answered as Ghostty would, and recorded what herdr sent. Real Ghostty was not involved.

Installed but not driven: Ghostty 1.4.0 (only its default config and key bindings were printed), Claude Code 2.1.353 and pi 1.10.0.

## Source revisions

| Source                              | Revision                                             |
| ----------------------------------- | ---------------------------------------------------- |
| kitty                               | `ef09fe0` (0.51.1 is the latest release)             |
| Ghostty                             | `v1.4.0` for paste behaviour, `d898337` for the rest |
| WezTerm, foot, Alacritty            | `d3ea91d`, `48bd13b`, `407c398`                      |
| tmux, zellij, herdr                 | `f1cad95`, `f9f665b`, `fc0f99a`                      |
| `ratatui-image`, crossterm, arboard | `3d58838`, `c3bf41d`, `9fec917`                      |
| Codex, pi, yazi                     | `52baeae`, `47d2394`, `cc02615`                      |
| ACP                                 | `15c44e1`                                            |
| T3 Code                             | `9c40f39`                                            |

[kitty-gfx]: https://sw.kovidgoyal.net/kitty/graphics-protocol/
[kitty-ph]: https://sw.kovidgoyal.net/kitty/graphics-protocol/#unicode-placeholders
[kitty-remote]: https://github.com/kovidgoyal/kitty/blob/ef09fe0674ff8b181a434a8fbc1cdc404be0f300/docs/graphics-protocol.rst#L472-L501
[kitty-clip]: https://sw.kovidgoyal.net/kitty/clipboard/
[kitty-dnd]: https://github.com/kovidgoyal/kitty/blob/ef09fe0674ff8b181a434a8fbc1cdc404be0f300/docs/dnd-protocol.rst
[kitty-boss]: https://github.com/kovidgoyal/kitty/blob/ef09fe0674ff8b181a434a8fbc1cdc404be0f300/kitty/boss.py#L3693-L3700
[kitty-window]: https://github.com/kovidgoyal/kitty/blob/ef09fe0674ff8b181a434a8fbc1cdc404be0f300/kitty/window.py#L2992-L3118
[kitty-screen]: https://github.com/kovidgoyal/kitty/blob/ef09fe0674ff8b181a434a8fbc1cdc404be0f300/kitty/screen.c#L7205-L7267
[ghostty-140]: https://ghostty.org/docs/install/release-notes/1-4-0
[ghostty-uni]: https://github.com/ghostty-org/ghostty/blob/d898337d17433100ae042a47a91934160f80c758/src/terminal/kitty/graphics_unicode.zig#L398-L425
[ghostty-1337]: https://github.com/ghostty-org/ghostty/blob/d898337d17433100ae042a47a91934160f80c758/src/terminal/osc/parsers/iterm2.zig
[ghostty-config]: https://github.com/ghostty-org/ghostty/blob/v1.4.0/src/config/Config.zig
[ghostty-app]: https://github.com/ghostty-org/ghostty/blob/v1.4.0/macos/Sources/Ghostty/Ghostty.App.swift
[ghostty-pasteboard]: https://github.com/ghostty-org/ghostty/blob/d898337d17433100ae042a47a91934160f80c758/macos/Sources/Helpers/Extensions/NSPasteboard%2BExtension.swift
[wez-feat]: https://github.com/wezterm/wezterm/blob/d3ea91de7c80dbf1d4833c1e636ca4c9efe42630/docs/features.md
[iterm-img]: https://iterm2.com/documentation-images.html
[iterm-codes]: https://iterm2.com/documentation-escape-codes.html
[iterm-dl]: https://iterm2.com/downloads.html
[foot-readme]: https://codeberg.org/dnkl/foot/src/commit/48bd13b4146401faef625d9bb19e3c2a70270210/README.md
[foot-ini]: https://codeberg.org/dnkl/foot/src/commit/48bd13b4146401faef625d9bb19e3c2a70270210/doc/foot.ini.5.scd
[ala-910]: https://github.com/alacritty/alacritty/issues/910
[ala-4763]: https://github.com/alacritty/alacritty/pull/4763
[yazi-drivers]: https://github.com/sxyazi/yazi/blob/cc02615c7cfba9371273e16b911bfa0776f55a16/yazi-adapter/src/drivers/drivers.rs
[yazi-clip]: https://github.com/sxyazi/yazi/blob/cc02615c7cfba9371273e16b911bfa0776f55a16/yazi-tty/src/sequence/clipboard.rs
[herdr-gfx]: https://herdr.dev/docs/configuration/
[herdr-remote]: https://github.com/herdrdev/herdr/blob/fc0f99a5c54e40e60270c4f91c20ebaef03bb924/docs/next/website/src/content/docs/persistence-remote.mdx#L57
[herdr-changelog]: https://github.com/herdrdev/herdr/blob/fc0f99a5c54e40e60270c4f91c20ebaef03bb924/CHANGELOG.md
[herdr-mac]: https://github.com/herdrdev/herdr/blob/fc0f99a5c54e40e60270c4f91c20ebaef03bb924/src/platform/macos.rs#L703
[tmux-changes]: https://github.com/tmux/tmux/blob/f1cad95ed745eb6826e9562526b6800018235dbb/CHANGES
[tmux-kitty]: https://github.com/tmux/tmux/blob/f1cad95ed745eb6826e9562526b6800018235dbb/image-kitty.c
[tmux-opt]: https://github.com/tmux/tmux/blob/f1cad95ed745eb6826e9562526b6800018235dbb/options-table.c#L1449
[zellij-parser]: https://github.com/zellij-org/zellij/blob/f9f665b2fd9246c91a6071ac755ba2aca4de28fe/zellij-server/src/panes/kitty_graphics/parser.rs#L500
[ri-readme]: https://github.com/ratatui/ratatui-image/blob/3d588381a4cd730c30786c8f117bd32a650dbc06/README.md
[ri-picker]: https://github.com/ratatui/ratatui-image/blob/3d588381a4cd730c30786c8f117bd32a650dbc06/src/picker.rs
[ri-57]: https://github.com/ratatui/ratatui-image/issues/57
[viuer]: https://crates.io/crates/viuer
[arboard]: https://github.com/1Password/arboard/blob/9fec917c093bb361dd8a0e905823959b4a86558f/README.md
[wlcr]: https://github.com/YaLTeR/wl-clipboard-rs
[codex-images]: https://github.com/openai/codex/blob/52baeae2e1fde193e0f879f33ba5c5e39d385686/codex-rs/tui/src/terminal_capabilities/images.rs
[codex-transcript]: https://github.com/openai/codex/blob/52baeae2e1fde193e0f879f33ba5c5e39d385686/codex-rs/tui/src/transcript_image.rs
[codex-paste]: https://github.com/openai/codex/blob/52baeae2e1fde193e0f879f33ba5c5e39d385686/codex-rs/tui/src/clipboard_paste.rs
[codex-clip]: https://github.com/openai/codex/blob/52baeae2e1fde193e0f879f33ba5c5e39d385686/codex-rs/tui/src/chatwidget/clipboard.rs
[pi-img]: https://github.com/earendil-works/pi/blob/47d23946e158de9b983627774f027b2cebd39bb3/packages/tui/src/terminal-image.ts
[pi-clip]: https://github.com/earendil-works/pi/blob/47d23946e158de9b983627774f027b2cebd39bb3/packages/coding-agent/src/utils/clipboard-image.ts
[pi-path]: https://github.com/earendil-works/pi/blob/47d23946e158de9b983627774f027b2cebd39bb3/packages/coding-agent/src/core/tools/path-utils.ts#L90
[pi-proc]: https://github.com/earendil-works/pi/blob/47d23946e158de9b983627774f027b2cebd39bb3/packages/coding-agent/src/utils/image-process.ts
[pi-resize]: https://github.com/earendil-works/pi/blob/47d23946e158de9b983627774f027b2cebd39bb3/packages/coding-agent/src/utils/image-resize-core.ts
[cc-interactive]: https://code.claude.com/docs/en/interactive-mode
[cc-changelog]: https://github.com/anthropics/claude-code/blob/main/CHANGELOG.md
[vision]: https://platform.claude.com/docs/en/build-with-claude/vision#image-limits-and-costs
[pdf]: https://platform.claude.com/docs/en/build-with-claude/pdf-support
[acp-content]: https://github.com/agentclientprotocol/agent-client-protocol/blob/15c44e1105511ca4459f8b6a1cd31b8eb92def58/docs/protocol/v1/content.mdx#L42-L68
[acp-init]: https://github.com/agentclientprotocol/agent-client-protocol/blob/15c44e1105511ca4459f8b6a1cd31b8eb92def58/docs/protocol/v1/initialization.mdx#L283
[t3-composer]: https://github.com/pingdotgg/t3code/blob/9c40f3923a1e1533d021d264ef7c9c517627d5da/docs/user/composer.md
