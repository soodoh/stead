# 429: Browser engine, extensions and streaming for Thread-owned tabs (feasibility)

Gathered 2026-12-23 for [soodoh/stead#429](https://github.com/soodoh/stead/issues/429). It answers whether the L6 browser requirements are feasible and with which engine. It doesn't design the feature.

**How far to trust it.** Everything below comes from reading source, specs and first-party docs. No browser was launched and nothing was measured. Statements marked _(inference)_ are my reasoning from those sources. [§9](#9-what-i-couldnt-verify) lists what needs a prototype.

## Sources

| Source | Revision |
| --- | --- |
| Chromium | tag `159.0.8154.112`, current Stable in Chrome for Testing. Paths starting `chrome/`, `content/`, `extensions/`, `headless/`, `media/`, `components/` or `build/` are in [this tree](https://github.com/chromium/chromium/tree/159.0.8154.112) |
| Chrome DevTools Protocol (CDP) | [`browser_protocol.json`](https://github.com/ChromeDevTools/devtools-protocol/blob/master/json/browser_protocol.json), `master` on 2026-12-23 |
| Chrome for Testing (CfT) | [README](https://github.com/GoogleChromeLabs/chrome-for-testing), [download JSON](https://googlechromelabs.github.io/chrome-for-testing/last-known-good-versions-with-downloads.json) |
| Firefox | [`release` branch](https://github.com/mozilla-firefox/firefox/tree/release), version 162.0.3. Paths starting `remote/` or `toolkit/` are in it |
| WebDriver BiDi | [`index.bs`](https://github.com/w3c/webdriver-bidi/blob/main/index.bs), `main` on 2026-12-23 |
| T3 Code | [`9c40f39`](https://github.com/pingdotgg/t3code/tree/9c40f3923a1e1533d021d264ef7c9c517627d5da/apps/server/src/preview). Bare `.ts` names in §6 are in that directory |
| terminal-browser | [`40b2bf0`](https://github.com/zenbu-labs/terminal-browser/tree/40b2bf0185350f49e4b90ef899c7dd9989720d95) (MIT) |
| Kitty graphics protocol | [`graphics-protocol.rst`](https://github.com/kovidgoyal/kitty/blob/master/docs/graphics-protocol.rst) |
| Stead | `333de80` |

## 1. Answer

**Feasible with Chromium. Not with stock Firefox, because it has no live frame stream.**

Use the full **Chrome for Testing `chrome` binary in new headless mode**, driven by Steady over CDP on a pipe. Run one browser process and one user-data directory per browser profile. Send JPEG frames over Steady's protocol and let each client draw them.

- Don't use `chrome-headless-shell`, which T3 uses. It is the old headless mode, which can't load extensions.
- Don't use branded Google Chrome. It ignores `--load-extension`.
- On musl hosts, let the user point Steady at the distribution's own Chromium.

Three requirements are only partly met today:

1. **Extension updates.** An unpacked extension never updates itself. Store installs with automatic updates look possible without a prompt on Linux, but not on macOS.
2. **Isolation with extensions.** Extensions load into a browser's default context only, so isolating Threads that use extensions costs one browser process each.
3. **Efficiency in the TUI.** CDP sends whole frames without damage information, and Kitty-protocol terminals can't take JPEG. The `stead` client has to decode, compare and re-encode.

## 2. Comparison

| | Chromium: CfT `chrome`, new headless | Chromium: `chrome-headless-shell` | Chromium embedded: CEF or Electron | Firefox 162 |
| --- | --- | --- | --- | --- |
| Extensions when headless | Yes | No | CEF off-screen: not the full Chrome layer. Electron: a subset of the APIs | Yes |
| Live frames | `Page.startScreencast`: JPEG or PNG, acknowledged | Same | Raw pixels with dirty rectangles | **None.** Screenshots, or a video file written in 10 s pieces |
| Input | CDP `Input.*` | Same | Native calls | BiDi `input.performActions` |
| From Rust, no Node | Yes, CDP | Yes, CDP | CEF: yes (`cef` crate). Electron: no, it is Node | Yes, BiDi |
| Persistent profile | User-data directory | Same | Yes | Profile directory |
| Isolation in one process | Browser contexts, but extensions only in the default one | Browser contexts | Not examined | User contexts |
| Linux x86_64 download | 209 MB | 132 MB | Not checked | 93 MB |
| Verdict | **Use** | Fine only if extensions are dropped | Fallback if streaming proves too costly | Reject for now |

## 3. Extensions

### 3.1 Chromium

**Which binary.**
- Chrome's docs say old headless "does not support loading extensions" and new headless does ([end-to-end testing](https://developer.chrome.com/docs/extensions/how-to/test/end-to-end-testing)). Since M132 old headless exists only as `chrome-headless-shell` (`headless/README.md`).
- The `--load-extension` lead is **confirmed**. Google announced its removal in Chrome 137 ([June 2025 news](https://developer.chrome.com/blog/extension-news-june-2025)). In source, the block is compiled in only for `GOOGLE_CHROME_BRANDING` (`chrome/browser/extensions/extension_service.cc`, `LoadExtensionsFromCommandLineFlag`). CfT isn't built with that branding (`build/config/chrome_build.gni`), so CfT and Chromium keep the flag.

**Ways to install one.**

| Method | Persists across restarts | Updates itself | Notes |
| --- | --- | --- | --- |
| `--load-extension` | No | No | `installed_loader.cc` skips command-line extensions at startup |
| CDP `Extensions.loadUnpacked` | **No** | No | A Chromium test asserts it isn't loaded on the next run (`devtools_extensions_browsertest.cc`, `ExtensionMarkedAsInstalledViaCdp`). Steady must load it again at every launch |
| External extension JSON naming the Web Store's update URL | Expected _(inference)_ | Expected _(inference)_ | Linux: installs without a prompt. macOS: the user must confirm in a dialog ([docs](https://developer.chrome.com/docs/extensions/how-to/distribute/install-extensions)) |
| Enterprise policy | Not examined further | Not examined further | CfT reads `/etc/opt/chrome_for_testing/policies` on Linux, which needs root (`policy_paths.cc`) |
| Clicking "Add" in the Web Store | Expected | Expected | The install prompt is browser UI, not page content (`webstore_private_api.cc`), so a page stream wouldn't show it _(inference)_ |

- **Where the JSON goes on Linux.** Chromium also reads an `extensions` directory next to its own binary (`DIR_EXTERNAL_EXTENSIONS` in `chrome/common/chrome_paths.cc`). Steady would own that directory, so this needs no root. It applies to every profile that uses that copy of the browser _(inference)_.
- **Updates.** The updater only handles auto-updateable install locations (`extension_updater.cc`). CfT itself has no auto-update ([CfT post](https://developer.chrome.com/blog/chrome-for-testing)). That is about the browser; the extension updater is separate code and I found no CfT exclusion in it. Don't copy Puppeteer's or Playwright's default flags blindly: Puppeteer passes `--disable-background-networking` and, unless told otherwise, `--disable-extensions` ([`ChromeLauncher.ts`](https://github.com/puppeteer/puppeteer/blob/main/packages/puppeteer-core/src/node/ChromeLauncher.ts)).
- **Manifest V2 is gone.** Chrome disabled it everywhere in 138, and the Web Store removed the last V2 extensions on 2026-08-31 ([timeline](https://developer.chrome.com/docs/extensions/develop/migrate/mv2-deprecation-timeline)).

**Pages and popups.**
- Extension pages open at `chrome-extension://<id>/...` like any page.
- CDP `Extensions.triggerAction` acts like a click on the toolbar button. It needs a tab in a real browser window (`extensions_handler.cc`). The popup then appears as its own `page` target ([Puppeteer guide](https://github.com/puppeteer/puppeteer/blob/main/docs/guides/chrome-extensions.md)). Steady would stream it as a second surface _(inference)_.
- Native browser UI isn't in the page's stream. T3 already works around this for `<select>` menus (§6). Extension permission prompts need the same thought.

### 3.2 Firefox

- The BiDi lead is **confirmed**. `webExtension.install` takes a path, an archive or base64. By default the install is temporary and is removed at shutdown. Firefox's own `moz:permanent` option makes it permanent, but only for packed archives (`remote/webdriver-bidi/modules/root/webExtension.sys.mjs`, `remote/shared/Addon.sys.mjs`).
- Permanent installs on release Firefox must be signed by Mozilla. Developer Edition, Nightly and ESR can turn that off ([signing overview](https://extensionworkshop.com/documentation/publish/signing-and-distribution-overview/)).
- The `ExtensionSettings` policy installs from addons.mozilla.org's "latest" URL and keeps the extension updated ([policy templates](https://mozilla.github.io/policy-templates/)).
- BiDi defines only `install` and `uninstall`. There is no equivalent of `Extensions.triggerAction`.

Firefox is better than Chromium at installing and updating extensions. It loses on streaming.

## 4. Streaming and input

### 4.1 Chromium

`Page.startScreencast` (CDP, experimental):
- **Formats:** JPEG or PNG, with a quality setting. Frames arrive base64-encoded in JSON.
- **Scaling:** `maxWidth` and `maxHeight` shrink the frame and keep its aspect ratio (`page_handler.cc`, `DetermineSnapshotSize`). T3 reports that screencasts ignore emulated device scale, so it launches with `--force-device-scale-factor=2` (`ServerBrowser.ts:2`).
- **Flow control:** each frame needs `screencastFrameAck`. `maxFramesInFlight` defaults to 3. `sendLastFrame` keeps the newest frame while waiting, trading throughput for latency.
- **Damage:** none. The metadata has scroll offsets, scale, device size and timestamps, but no changed rectangle, and each event carries the whole frame.
- **Rate:** the capturer's minimum period is 10 ms (`devtools_video_consumer.cc`), so CDP itself doesn't impose T3's 30 fps.

Alternatives in Chromium:
- `Page.startScreenRecording` (experimental) encodes AV1 in fragmented MP4, with a keyframe every two seconds at the configured rate, into a stream a client reads with `IO.read` (`media_recorder.cc`, `devtools_media_encoding_service_impl.cc`). It could suit the web UI for video-heavy pages, but it is a recording API with no per-frame acknowledgement. A TUI would need an AV1 decoder. A screencast and a recording can't run in the same CDP session at once.
- CEF's off-screen `OnPaint` gives raw pixels plus `dirtyRects` ([`cef_render_handler.h`](https://github.com/chromiumembedded/cef/blob/master/include/cef_render_handler.h)). But windowless rendering always uses the "Alloy" style, which has less browser functionality than the "Chrome" style ([`cef_types_runtime.h`](https://github.com/chromiumembedded/cef/blob/master/include/internal/cef_types_runtime.h)). So CEF trades extensions for damage information.

Input is CDP `Input.*`: mouse, keyboard, touch, text insertion, IME composition and drag. The agent and the owner use the same page target, so they drive the same tab.

### 4.2 Firefox

The "no streaming equivalent" lead needs a **correction**. Firefox and the BiDi spec now have `browsingContext.startScreencast`, and it was already in Firefox 155. It doesn't solve this problem:
- The spec says it "starts the screencast of a given navigable and writes it to a file".
- Firefox uses `MediaRecorder` with a 10-second timeslice, so data reaches the file about every 10 seconds (`browsingContext.sys.mjs`, `mediaRecorder.start(10000)`).

That leaves polling `browsingContext.captureScreenshot`, or carrying a patched Firefox. Neither suits an interactive tab. A shorter timeslice or a frame event upstream would change this verdict.

### 4.3 Bandwidth and latency

I found **no published measurements** from Chromium, T3 or terminal-browser. T3's code shows what its authors needed in practice (§6).

Sending raw pixels isn't an option. By arithmetic, one 1280×800 RGB frame is 3.1 MB, or 4.1 MB in base64. At 30 fps that is 123 MB/s, and four times that at 2x scale. So Steady should send compressed frames over the network and leave raw pixels to the last hop, inside the machine the terminal runs on.

## 5. Drawing it in the clients

**Web UI.** JPEG binary messages drawn on a canvas. T3 does this today.

**TUI.** What ratatui can use:

| Protocol | Pixel formats | Partial updates | Terminals |
| --- | --- | --- | --- |
| Kitty graphics | RGB, RGBA, PNG. **No JPEG** | Yes: more images on top, or animation frames that carry only a changed rectangle | kitty, Ghostty, WezTerm, Konsole, iTerm2, Warp, xterm.js (partly) |
| iTerm2 inline images | Any image format macOS supports | No _(inference)_ | iTerm2, xterm.js |
| Sixel | Palette-based | No _(inference)_ | xterm.js, and others I didn't check one by one |
| Half-block characters | Two colours per cell | Yes, as cells | Any |

- [`ratatui-image`](https://github.com/ratatui/ratatui-image) 12.0.0 (2026-12-19, MIT) detects all of these and falls back to half-blocks. It is built for images rather than 30 fps video, so expect to write the Kitty path ourselves _(inference)_.
- **Shared memory or temporary files** work when the program and the terminal are on the same machine. `stead` runs beside the terminal even when Steady is remote, so a remote browser still gets the fast last hop. Running `stead` itself over SSH loses it and needs inline zlib or PNG.
- **Unicode placeholders** (kitty 0.28+) tie an image to ordinary text cells, which suits ratatui's cell buffer.
- **Detection:** send a query action followed by a device-attributes request. No graphics reply means no support.
- **Quota:** kitty keeps 320 MB of images per screen buffer, so old frames must be deleted.
- **Work per frame:** decode JPEG, compare with the previous frame, send only changed rectangles.

**Without graphics,** half-blocks give one pixel per column and two per row, so page text isn't readable _(inference)_. The honest fallback is a card with the title, URL and state, an "open in the web UI" action, and possibly a text snapshot of the page. terminal-browser's engine does the same: without graphics it draws a box labelled "live view" (`pixel/AGENT-DOCS.md`, "Cell rendering").

## 6. How the two reference products work

### T3 Code

- **Engine:** pinned `chrome-headless-shell` 159.0.8154.112 for Linux (x64, arm64), macOS and Windows, downloaded on first use and checked by size and SHA-256 (`PreviewBrowser.ts`). Driven with `playwright-core`, so it needs Node. **No extension support.**
- **Second path:** the desktop app can draw the tab itself, and the server attaches to it over CDP (`DesktopBrowserChannel.ts`). `PreviewTunnel.ts` carries raw TCP to the server's loopback ports, one connection per WebSocket, so a local page can reach a remote dev server.
- **Profiles:** a persistent directory and its own browser process per named profile. Incognito tabs, and agent tabs with no profile, get a throwaway context in one shared browser (`ServerBrowserContexts.ts`, `ServerBrowser.ts:1270`). Threads using the same named profile share its cookies.
- **Streaming** (`ServerBrowserStream.ts`, `ServerBrowser.ts:3740`, `PreviewFrameWindow.ts`):
  - a separate WebSocket per viewer, with compression off;
  - JPEG at quality 70. During motion it drops to half size and quality 50, then sends a sharp still after 200 ms of quiet;
  - acknowledgements spaced 33 ms apart, so about 30 fps;
  - one frame in flight on slow links and up to six on fast ones, judged with an empty probe message. Only the newest waiting frame is kept;
  - a viewer whose socket buffer would pass 8 MiB is disconnected;
  - unwatched pages stop painting, because headless pages paint on the CPU.
- **Shared control:** one controller at a time. Taking over finishes running work first, and an interrupted agent is told to take a new snapshot (`SessionControl.ts`).
- **What the stream can't show** needs its own messages: `<select>` menus, file pickers, dialogs, downloads, clipboard and cursor shape.
- **Host setup:** Ubuntu's AppArmor blocks Chrome's sandbox for downloaded builds, so T3 ships a `browser setup` command. The sandbox also refuses to run as root (`PreviewBrowserHost.ts`).

### terminal-browser

- **Engine:** Electron 45.5.0 with its own Chromium patches (`pixel/electron/patches`), so Node and a custom Electron build. It isn't a base for Steady.
- **Drawing:** off-screen rendering delivers an IOSurface on macOS or shared memory on Linux, with Chromium's damage rectangle. It compares damaged rows with the last frame, merges changes into at most 32 patches, and places them as Kitty images over a base image. Ghostty 1.2+ and kitty get patches. Other terminals and tmux get full frames (`pixel/AGENT-DOCS.md`, "Rendering").
- **Transport:** shared memory, then temporary files, then inline zlib. Always inline over SSH.
- **Remote:** its README recommends running the browser locally and proxying its network through SSH, because otherwise every frame crosses the network. Stead's requirement is the opposite: the browser runs on the Thread's Environment.
- **Extensions:** **not supported.** The README lists them as still to come. Electron supports only a subset of the extension APIs, only unpacked extensions, and must reload them at each start ([Electron docs](https://www.electronjs.org/docs/latest/api/extensions)).

Its patching method is the right model for `stead`'s last hop. Its engine isn't.

## 7. Running it from Steady

**Rust, no Node.**
- [`chromiumoxide`](https://crates.io/crates/chromiumoxide) 0.9.1 (MIT or Apache-2.0) is async and generated from the CDP definitions. Its last commit was 2026-04-03, and I saw only a debugging-port option in its config, no pipe.
- Steady needs few CDP domains, so a small client of our own over the pipe is realistic _(inference)_.
- For Firefox, the BiDi crates `webdriverbidi` and `rustenium` have under 1,000 recent downloads each.

**Use `--remote-debugging-pipe`, not a port.** Chrome reads commands on fd 3 and answers on fd 4 (`content_switches.cc`). A port would let any local process that can reach it drive the signed-in browser _(inference)_.

**Profiles and isolation.**
- New headless mode runs incognito unless given `--user-data-dir` (`headless_mode_init.cc`), so always pass one.
- CDP `Target.createBrowserContext` gives isolated, incognito-like contexts in one process. But `Extensions.loadUnpacked` always installs into the default context, and Playwright documents extensions as working only with a persistent context.
- So a Thread that needs both extensions and isolation needs its own process and user-data directory. Threads that share a profile share cookies, logins and extension state.

**Distribution.**

| | CfT `chrome` 159 | Firefox 162 |
| --- | --- | --- |
| macOS arm64 | 202 MB | 169 MB |
| Linux x86_64 | 209 MB | 93 MB |
| Linux arm64 | 207 MB. Official since 153 | 83 MB |
| musl | No official build. Alpine edge has Chromium 159.0.8154.58 for both architectures | No official build. Alpine edge has Firefox 162.0.1 |

- **Size:** these are compressed downloads. They are too big for Stead's release archive ([ADR 0016](https://github.com/soodoh/stead/blob/main/docs/adr/0016-one-archive-per-target-from-our-own-release-job.md)), so download on first use.
- **libc:** Steady's static musl binary can start a glibc browser on a glibc host. On a musl host it can't use CfT. Alpine's stable branches can lag badly: v3.23 has Chromium 149.
- **Containers:** the browser needs system libraries. CfT's archive lists its Debian packages in `deb.deps`. The published `steady` image is debian-slim and should stay without a browser, as it does with harnesses. The sandbox needs user namespaces and a non-root user.
- **Security updates:** CfT never updates itself, so Steady or a Stead release must move the pin quickly. T3 also notes that headless shell has no certificate revocation set and refuses pins below a certain build. I didn't check whether the full CfT binary has the same gap.
- **Licence:** Chromium is BSD-3-Clause and Firefox is MPL-2.0. Downloading from Google at run time avoids redistributing CfT. I found no clear redistribution terms for CfT, so don't bundle it without checking.

## 8. Risks, and what v1 could make hard later

**Main risks**

1. **Extension updates and store installs** are the least certain requirement, especially on macOS.
2. **CPU on headless Linux.** Painting, JPEG encoding, then decoding and comparing in the client, all in software.
3. **Security.** Agents drive a browser holding the owner's logins, on a machine reachable remotely, with extensions that can read every page. The sandbox must stay on.
4. **Patch cadence.** A stale pinned browser is a real exposure.
5. **Experimental APIs.** The CDP `Extensions` domain and screencast are both marked experimental. Pinning the browser version contains this.

**v1 choices to look at now**

| v1 choice | State at `333de80` | Concern |
| --- | --- | --- |
| **Layout Tab kinds** | `TabKind` in `crates/stead-protocol/src/layout.rs` is closed: `terminal` and `takeover`. Another kind fails to decode, and so does another layout version | **Needs a decision before protocol major 1.** After that, a lagging client that meets a `browser` Tab loses the Thread's whole layout, not just that Tab. An unknown-kind placeholder, as Thread log items have, or hiding such Tabs from clients without the capability would fix it |
| **Outbound queue** ([#92](https://github.com/soodoh/stead/issues/92), M2) | One bounded queue per connection. Overflow rules exist for Terminals, logs and the index | Frames need a third rule: keep only the newest. They also mustn't delay Terminal output or approvals. Keep the queue's rules per stream, and don't assume one connection per client |
| **Binary frames** | A u32 stream id, then raw bytes, up to 16 MiB | Fine. A browser stream can put its own header (sequence, size, rectangle, codec) in the bytes |
| **Streams and cursors** | `Stream` is non-exhaustive with an `Unsupported` arm. Terminals already have no cursor | Fine |
| **Holders** ([ADR 0007](https://github.com/soodoh/stead/blob/main/docs/adr/0007-one-holder-process-per-terminal-and-harness-process.md)) | A pipe holder with a durable spool, and a PTY holder | A browser fits neither: it needs fds 3 and 4, and spooling frames would be wasteful. A third holder kind is additive. Without one, a Steady restart closes the tabs, which may be acceptable |
| **Thread ownership** | Archiving a Thread ends its Terminals | A profile may be shared, so tab lifetime and profile lifetime must be separate |

Only the first row looks costly to change later. The second is cheap if it's kept in mind while M2 is built.

## 9. What I couldn't verify

- Any real bandwidth, latency, frame rate, CPU or memory figure.
- That a Web Store extension installs through external JSON and then updates itself in headless CfT on Linux.
- Any store install on headless macOS, including whether the confirmation can be answered without a window.
- Whether an unpacked extension's stored data survives being loaded again at each launch.
- Whether `enableInIncognito` makes an extension work inside CDP-created contexts.
- That a popup opened by `Extensions.triggerAction` can be screencast in headless mode. The docs show it as a page target, nothing more.
- Whether changed-tile comparison works well on decoded JPEG. Identical pixels should encode the same way at a fixed quality, but quality changes would mark everything as changed.
- CfT's redistribution terms, and whether it can fetch certificate revocation data.

**A prototype should come first when L6 starts.** On headless Linux and macOS: launch CfT over the pipe from Rust, load one unpacked and one store extension, restart, open a popup, and stream a scrolling page to Ghostty and to a browser while recording bytes, latency and CPU.
