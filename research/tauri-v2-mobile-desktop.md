# Tauri v2 mobile and desktop: webview limits, native plugins, and UI feel

Research for [soodoh/stead#729](https://github.com/soodoh/stead/issues/729) under [Map: Native mobile and desktop clients (Phase L4) (#728)](https://github.com/soodoh/stead/issues/728).

**Snapshot date:** December 2026. Primary-source versions inspected: `tauri` `v2.13.1` (`tauri-v2.13.1` tag, Dec 2026), `wry` `v0.58.2`, `tao` `v0.38.0`, `tauri-apps/plugins-workspace` (`v2` branch), and Stead `HEAD` (`crates/stead-client`, `packages/client`, `packages/web`, `deny.toml`, `.github/workflows/ci.yml`).

> **Scope note:** This document reports primary-source facts and trade-offs only. Go/no-go and stack decisions belong to downstream grilling tickets ([#732](https://github.com/soodoh/stead/issues/732), [#733](https://github.com/soodoh/stead/issues/733), [#734](https://github.com/soodoh/stead/issues/734), [#735](https://github.com/soodoh/stead/issues/735)).

---

## Executive summary

1. **Tauri v2 has closed several early iOS `WKWebView` papercuts, but core webview UX and resilience gaps remain.** As of `tauri` `v2.13.1`, Tauri natively supports hiding/replacing the iOS keyboard accessory bar (`disableInputAccessoryView` / `with_input_accessory_view_builder`) and auto-reloads `WKWebView` when iOS kills the WebContent process (`webViewWebContentProcessDidTerminate`). However, `wry` disables iOS outer scroll bounce (`scrollView.setBounces(false)`), does **not** enable iOS `allowsBackForwardNavigationGestures` (macOS-only in `wry`), still has open Android keyboard/viewport bugs (`tauri#7868`, `tauri#10631`) and an open iPadOS resume layout bug (`tauri#15367`), and on Android does **not** handle `WebViewClient.onRenderProcessGone` (`wry#1901`) — meaning a renderer OOM kill terminates the entire app process.
2. **Almost every native feature on Stead's Phase L4 value bar still requires custom Swift and Kotlin code.** Of the 30 official plugins in `tauri-apps/plugins-workspace`, only haptics, deep-link, biometric prompt, barcode scanner, clipboard, and dialog/file-picker help mobile directly. `tauri-plugin-notification` (`v2.8.1`) remains **strictly local-only** (no APNs, FCM, or UnifiedPush, and its iOS handler force-unwraps an in-memory map of local notifications). There are no official plugins for remote push, Live Activities (`ActivityKit`), App Intents, `WatchConnectivity`, iOS Keychain / Android Keystore key storage, native share sheets, native speech/audio sessions, or Android foreground services.
3. **For streaming `Thread log` updates and `Terminal` binary frames, Tauri `Channel` has non-obvious serialization and round-trip costs compared to direct `wss://` in `packages/client`.** In `tauri` `crates/tauri/src/ipc/channel.rs`, `Channel::send(InvokeResponseBody::Raw(bytes))` encodes payloads under `1 KiB` (macOS/iOS/Linux) or `16 KiB` (Android) as a **JSON array of integers** inside `webview.eval(...)`, and queues larger payloads for an `eval` + custom-protocol `fetch` round-trip. Direct `wss://` from `packages/client` inside the webview avoids double JSON parse/serialize and IPC hops for remote **Routes**, while Rust (`stead-client`) is only strictly required for local Unix socket / SSH **Routes** on desktop, `HTTPS_PROXY`/`NO_PROXY` overrides, native Keychain/Keystore signing, and headless background actions.
4. **Desktop + web UI sharing (`packages/web`) is realistic for React views and `ThreadLogCache`, but platform divergence is substantial.** Routing, deep links, responsive/touch chrome, **Device** key storage, desktop window/tray chrome, and three distinct webview engines (WKWebView, Android System WebView, Linux WebKitGTK 4.1 — with Wayland/DMA-BUF quirks) all diverge.
5. **Licensing is compatible on the Rust crate side, but Linux desktop breaks Stead's `musl` build/release model.** Core Tauri crates and official plugins are `MIT` / `Apache-2.0` (compatible with `deny.toml` and ADR 0009), though full transitive resolution was not run in this workspace. On Linux, `webkit2gtk` / `gtk` dynamically link against LGPL-2.x glibc system libraries and **cannot** target Stead's `x86_64-unknown-linux-musl` / `aarch64-unknown-linux-musl` CI and release targets (`deny.toml`, ADR 0016). Mobile CI also adds Xcode (colliding with Stead's scarce macOS GitHub runners in `.github/workflows/ci.yml`), Android SDK/NDK, and Gradle.

---

## 1. Mobile webview UI & UX quirks

Tauri v2 renders mobile UI inside the OS webview via `wry`: `WKWebView` on iOS and `android.webkit.WebView` on Android.

### Scrolling physics and rubber-banding
- **Verified (`wry` source):** On iOS, `wry` explicitly disables native `UIScrollView` rubber-banding on the outer `WKWebView` during initialization: `scroll_view.setBounces(false)` ([`tauri-apps/wry` `src/wkwebview/mod.rs`](https://github.com/tauri-apps/wry/blob/dev/src/wkwebview/mod.rs)). Inner scrollable DOM containers (`overflow-y: auto`) still use WebKit's CSS momentum scrolling and overscroll physics (controllable with CSS `overscroll-behavior`), but the outer viewport does not bounce unless modified via native `with_webview` / ObjC hooks.
- **Verified (Android):** Android `WebView` provides Chromium's stretch overscroll effect on scrollable containers by default, controllable via CSS `overscroll-behavior`.

### Safe areas and Android edge-to-edge
- **Verified (`tauri` template):** Tauri's Android template calls `enableEdgeToEdge()` in `MainActivity.onCreate` and targets `compileSdk = 37`, `targetSdk = 37` ([`tauri-apps/tauri` `crates/tauri-cli/templates/mobile/android/app/src/main/MainActivity.kt`](https://github.com/tauri-apps/tauri/blob/dev/crates/tauri-cli/templates/mobile/android/app/src/main/MainActivity.kt), [`build.gradle.kts`](https://github.com/tauri-apps/tauri/blob/dev/crates/tauri-cli/templates/mobile/android/app/build.gradle.kts)).
- **Verified (Android WebView docs):** On Android 15+ (`targetSdk >= 35`), edge-to-edge is enforced. Android WebView bridges `WindowInsetsCompat` (`displayCutout` and `systemBars`) to CSS `env(safe-area-inset-*)` starting in **WebView M136** (fullscreen only) and **M144+** (all WebViews), and `ime()` visual viewport resizing in **M139+** ([Android Developers: Handle window insets in WebView](https://developer.android.com/develop/ui/views/layout/webapps/webview#window-insets)). On devices with older Android System WebView builds, `env(safe-area-inset-*)` returns `0px` and requires native `WindowInsetsCompat` padding on the parent container or injecting CSS variables from Kotlin.
- **Verified (iOS):** `WKWebView` supports `<meta name="viewport" content="viewport-fit=cover">` with `env(safe-area-inset-*)`, though `UIScrollView.contentInsetAdjustmentBehavior` can cause unexpected top/bottom whitespace if not coordinated with CSS safe-area padding.

### Software keyboard resize and composer pinning
- **iOS keyboard accessory bar (Done / ↑↓ toolbar) — Verified (`tauri` `v2.13.1` + `wry`):** Earlier Tauri v2 builds required ObjC method swizzling to hide `WKWebView`'s input accessory bar. As of `tauri-v2.13.1`, this is built in:
  - `tauri.conf.json` exposes `disableInputAccessoryView: true` ([`tauri-utils/src/config.rs`](https://github.com/tauri-apps/tauri/blob/tauri-v2.13.1/crates/tauri-utils/src/config.rs)).
  - Rust exposes `WebviewWindowBuilder::with_input_accessory_view_builder` (iOS-only), wired to `WryWebView::input_accessory_view` ([`tauri/src/webview/webview_window.rs`](https://github.com/tauri-apps/tauri/blob/tauri-v2.13.1/crates/tauri/src/webview/webview_window.rs), [`wry/src/wkwebview/class/wry_web_view.rs`](https://github.com/tauri-apps/wry/blob/dev/src/wkwebview/class/wry_web_view.rs)). Note that `with_input_accessory_view_builder` exposes `objc2_ui_kit::UIView` directly and its doc comment warns it is not semver-stable across minor releases.
- **`interactive-widget=resizes-content` — Verified (WebKit Bugzilla + MDN BCD):**
  - Android WebView (`webview_android`) has supported `interactive-widget=resizes-content` since **Chrome/WebView 108** ([MDN `browser-compat-data` `interactive-widget.json`](https://github.com/mdn/browser-compat-data/blob/main/html/elements/meta/name/viewport/interactive-widget.json)).
  - WebKit only resolved `interactive-widget` support in **WebKit Bug 259770** (Nov 2026), shipping in **Safari / iOS 27.3** ([WebKit Bug 259770](https://bugs.webkit.org/show_bug.cgi?id=259770), [MDN BCD `interactive-widget.json`](https://github.com/mdn/browser-compat-data/blob/main/html/elements/meta/name/viewport/interactive-widget.json)). Any iOS version prior to 27.3 ignores `interactive-widget=resizes-content` and overlays the keyboard, leaving a pinned composer reliant on `window.visualViewport` resize events or native `UIKeyboardWillChangeFrameNotification` bridging (which often lags behind the native keyboard spring animation by 1+ frames).
- **Android keyboard bugs — Verified (Tauri GitHub issues):** Tauri's generated `AndroidManifest.xml` does not declare `android:windowSoftInputMode` ([`AndroidManifest.xml`](https://github.com/tauri-apps/tauri/blob/dev/crates/tauri-cli/templates/mobile/android/app/src/main/AndroidManifest.xml)). Two relevant issues remain **open** in `tauri-apps/tauri`:
  - [`tauri#7868`](https://github.com/tauri-apps/tauri/issues/7868): Android keyboard overlay vs. push/resize behavior fluctuating inconsistently between launches.
  - [`tauri#10631`](https://github.com/tauri-apps/tauri/issues/10631): `visualViewport` height failing to reflect the mobile software keyboard height reliably in Tauri Android webviews.

### Swipe-back gestures
- **Verified (`wry` source):** On Apple platforms, `webview.setAllowsBackForwardNavigationGestures(...)` is called **only inside `#[cfg(target_os = "macos")]`** ([`wry/src/wkwebview/mod.rs`](https://github.com/tauri-apps/wry/blob/dev/src/wkwebview/mod.rs)). It is **not** wired for iOS. Achieving interactive iOS edge-swipe-back requires either enabling it via native `with_webview` ObjC access (which only navigates `WKWebView` history, not custom SPA views without URL history entries) or re-implementing swipe gestures in JS (without native `UINavigationController` spring curves or previous-screen snapshots).
- **Verified (`wry` Android source):** `WryActivity` installs an `OnBackPressedCallback` that calls `mWebView.goBack()` if `canGoBack()`, otherwise disables itself and invokes the deprecated `this@WryActivity.onBackPressed()` ([`wry/src/android/kotlin/WryActivity.kt`](https://github.com/tauri-apps/wry/blob/dev/src/android/kotlin/WryActivity.kt)). Calling `onBackPressed()` with an always-enabled callback conflicts with Android 14+/15 predictive-back gesture previews unless overridden in `MainActivity.kt`.

### Text selection, context menus, haptics, and share sheet
- **Text selection & context menus (Verified — `wry` / `tauri` source):** Selection handles, loupes, and Copy/Look Up callouts are the webview's DOM text selection (`-webkit-user-select`, `-webkit-touch-callout`), not native UIKit/Android views. `wry` exposes `setAllowsLinkPreview` for iOS/macOS (`allowLinkPreview` in `tauri.conf.json`, though the Rust `WebviewWindowBuilder::allow_link_preview` method is gated `#[cfg(target_os = "macos")]` in [`webview_window.rs`](https://github.com/tauri-apps/tauri/blob/tauri-v2.13.1/crates/tauri/src/webview/webview_window.rs)). Native iOS `UIContextMenuInteraction` menus (e.g., long-press preview on a **Thread** row) do not exist out of the box; web-rendered menus lack native blur/haptic/spring behavior.
- **Haptics (Verified — official plugin):** [`tauri-plugin-haptics`](https://github.com/tauri-apps/plugins-workspace/tree/v2/plugins/haptics) (`Apache-2.0 OR MIT`) supports iOS and Android (no-op/unsupported on desktop). On iOS ([`HapticsPlugin.swift`](https://github.com/tauri-apps/plugins-workspace/blob/v2/plugins/haptics/ios/Sources/HapticsPlugin.swift)), it wraps `UIImpactFeedbackGenerator`, `UINotificationFeedbackGenerator`, `UISelectionFeedbackGenerator`, and `CHHapticEngine`. On Android, it maps to hardware vibrator waveforms (note open device-specific bug [`plugins-workspace#2023`](https://github.com/tauri-apps/plugins-workspace/issues/2023) on Pixel 9 Pro XL).
- **Share sheet (Verified — missing):** There is **no** official share-sheet plugin in [`tauri-apps/plugins-workspace`](https://github.com/tauri-apps/plugins-workspace/tree/v2/plugins). Invoking iOS `UIActivityViewController` or Android `Intent.ACTION_SEND` (or acting as a Share Extension target) requires custom Swift/Kotlin plugin code or a third-party crate.

### Cold-start, memory, and process-kill resilience
- **iOS WebContent process termination — Verified (`tauri` `v2.13.1` + `wry`):** `WKWebView` runs web content in a separate OS-managed WebContent process that iOS Jetsam kills aggressively when backgrounded or under memory pressure. Previously this left Tauri iOS apps stuck on a blank white screen ([`tauri#14371`](https://github.com/tauri-apps/tauri/issues/14371), closed). `tauri-v2.13.1` now installs a default `on_web_content_process_terminate_handler` that automatically calls `webview.reload()` ([`tauri-runtime-wry/src/lib.rs`](https://github.com/tauri-apps/tauri/blob/tauri-v2.13.1/crates/tauri-runtime-wry/src/lib.rs), [`wry/src/wkwebview/class/wry_navigation_delegate.rs`](https://github.com/tauri-apps/wry/blob/dev/src/wkwebview/class/wry_navigation_delegate.rs)).
  - **Trade-off for Stead:** Auto-reload eliminates the permanent blank screen, **but** it destroys all in-memory JS state (`packages/client` `ThreadLogCache`, active WebSockets, scroll position, unsaved **Draft** text unless persisted, and any open **Terminal** view), forcing a full reload and cursor-based resubscribe on resume.
  - **Open iPadOS resume bug:** [`tauri#15367`](https://github.com/tauri-apps/tauri/issues/15367) (open) reports `WKWebView` shrinking to roughly half screen width after returning from background on iPadOS until the device is rotated.
- **Android WebView renderer crash/OOM — Verified (`wry#1901`, open):** `RustWebViewClient.kt` overrides `shouldInterceptRequest`, `shouldOverrideUrlLoading`, `onPageStarted`, `onPageFinished`, and `onReceivedError`, but does **not** override `WebViewClient.onRenderProcessGone` ([`wry/src/android/kotlin/RustWebViewClient.kt`](https://github.com/tauri-apps/wry/blob/dev/src/android/kotlin/RustWebViewClient.kt), [`tauri-apps/wry#1901`](https://github.com/tauri-apps/wry/issues/1901)). Android's documented default when `onRenderProcessGone` is unhandled is to **kill the entire host application process** — terminating both the Rust runtime and any running foreground service.
- **Cold-start latency and RAM overhead (Unverified on hardware):** Launching a Tauri mobile app incurs native process start + Rust runtime init + OS WebView creation + JS bundle parse/React mount. Exact cold-start milliseconds, steady-state RSS, and IPA/APK sizes for a React + shadcn/ui Stead frontend were **not** benchmarked on physical iOS/Android hardware in this investigation.

---

## 2. Native capabilities & plugins: official coverage vs. custom Swift/Kotlin

### Official `tauri-apps/plugins-workspace` inventory (`v2` branch)
Inspected directly from [`tauri-apps/plugins-workspace/plugins/`](https://github.com/tauri-apps/plugins-workspace/tree/v2/plugins) (30 plugins total):

| Capability | Official Tauri v2 plugin? | Mobile (iOS / Android) status | Gap for Stead Phase L4 |
| --- | --- | --- | --- |
| Local notifications | `tauri-plugin-notification` (`v2.8.1`) | Yes (local only) | **No remote push** (APNs / FCM / UnifiedPush) |
| Remote push + silent/actionable push | **None** | — | Requires custom Swift + Kotlin plugin |
| Live Activities (`ActivityKit`) | **None** | — | Requires Swift Widget Extension + App Groups + FFI |
| App Intents / Siri Shortcuts | **None** | — | Requires native Swift `AppIntents` target/code |
| `WatchConnectivity` / watchOS | **None** | — | Requires watchOS Xcode target + Swift `WCSession` |
| Keychain / Android Keystore keys | **None** (`stronghold` is file vault; `biometric` is prompt only) | — | Requires custom Swift Keychain + Kotlin Keystore plugin |
| Native speech / `AVAudioSession` | **None** | — | Requires custom Swift + Kotlin plugin |
| Background execution / Foreground Service | **None** | — | Requires custom Swift `BGTaskScheduler` + Kotlin `ForegroundService` |
| Share sheet / Share extension | **None** | — | Requires custom Swift + Kotlin plugin |
| Haptics | `tauri-plugin-haptics` | Yes (iOS + Android) | Ready (modulo device bugs like `#2023`) |
| Deep links / Universal & App Links | `tauri-plugin-deep-link` | Yes (all platforms) | Ready for pairing links & notification taps |
| QR / Barcode scanning | `tauri-plugin-barcode-scanner` | Yes (iOS + Android) | Ready for **Device** pairing QR codes |
| Biometric prompt | `tauri-plugin-biometric` | Yes (iOS + Android) | Prompt only — does not hold cryptographic keys |
| Clipboard, Dialog/File picker, Opener | `clipboard-manager`, `dialog`, `opener` | Yes (all platforms) | Ready (note open iOS file-picker issues [`#3030`](https://github.com/tauri-apps/plugins-workspace/issues/3030)) |
| Desktop shell (tray, shortcuts, single-instance, autostart, window-state) | `tray-icon` (core), `global-shortcut`, `single-instance`, `autostart`, `window-state`, `cli`, `positioner` | Desktop only | Ready for macOS/Linux desktop |

### Deep dive on Stead's key native requirements

#### Remote push notifications & actionable buttons (APNs / FCM / UnifiedPush)
- **Verified (`tauri-plugin-notification` `v2.8.1` source):** ADR 0013's observation still holds in late 2026: `tauri-plugin-notification` is **strictly local-only**.
  - On iOS ([`NotificationPlugin.swift`](https://github.com/tauri-apps/plugins-workspace/blob/v2/plugins/notification/ios/Sources/NotificationPlugin.swift), [`NotificationHandler.swift`](https://github.com/tauri-apps/plugins-workspace/blob/v2/plugins/notification/ios/Sources/NotificationHandler.swift)), it schedules local `UNNotificationRequest`s via `UNUserNotificationCenter`, never registers for remote APNs tokens (`registerForRemoteNotifications()`), and its `toActiveNotification` method force-unwraps `notificationsMap[request.identifier]!` (an in-memory dictionary populated only by local `show()` calls) — meaning an incoming remote APNs notification would crash the handler if it shared `UNUserNotificationCenterDelegate`.
  - On Android ([`NotificationPlugin.kt`](https://github.com/tauri-apps/plugins-workspace/blob/v2/plugins/notification/android/src/main/java/NotificationPlugin.kt)), it wraps local `NotificationManager` + `POST_NOTIFICATIONS` only, with no FCM (`FirebaseMessagingService`) or UnifiedPush distributor receiver.
  - **Actionable buttons:** `tauri-plugin-notification` *does* implement `registerActionTypes` (`UNNotificationCategory` / `UNTextInputNotificationResponse` on iOS, action intents on Android, and `notify-rust`/`zbus` actions on desktop — with macOS showing 2+ actions under an "Options" menu per [`desktop.rs`](https://github.com/tauri-apps/plugins-workspace/blob/v2/plugins/notification/src/desktop.rs)). However, for **remote** **Needs you** push actions (e.g., Approve/Deny directly from lock screen or Apple Watch without launching the webview), Stead must implement its own native Swift `UNUserNotificationCenterDelegate` + APNs registration (and optionally a Notification Service Extension) plus Kotlin FCM/UnifiedPush receivers that can sign and deliver the response to **Steady** natively without waiting for the WebView to boot.

#### Live Activities, App Intents, and `WatchConnectivity`
- **Verified (`tauri-cli` iOS template):** `tauri ios init` generates an Xcode project under `src-tauri/gen/apple/` using **XcodeGen** from [`crates/tauri-cli/templates/mobile/ios/project.yml`](https://github.com/tauri-apps/tauri/blob/dev/crates/tauri-cli/templates/mobile/ios/project.yml). That template creates a single `{{app.name}}_iOS` application target with a `Build Rust Code` pre-build script.
- Adding a **Widget Extension** (mandatory for `ActivityKit` Live Activities), a **watchOS companion target** (`WatchConnectivity`), or a **Notification Service Extension** requires:
  1. Adding targets, entitlements, and **App Groups** to `project.yml` (via a custom Handlebars template configured in `bundle > ios > template`, because re-running `tauri ios init` overwrites `src-tauri/gen/apple/`).
  2. Writing native Swift code for `ActivityKit` / `AppIntents` / `WCSession` and bridging state to/from Rust via a custom Tauri mobile plugin (which uses `swift-rs` under the hood, visible in [`crates/tauri/Cargo.toml`](https://github.com/tauri-apps/tauri/blob/tauri-v2.13.1/crates/tauri/Cargo.toml)).

#### Keychain / Android Keystore secure storage for Ed25519 **Device** keys
- **Verified (`tauri-plugin-stronghold` & `tauri-plugin-biometric` source):**
  - [`tauri-plugin-stronghold`](https://github.com/tauri-apps/plugins-workspace/blob/v2/plugins/stronghold/Cargo.toml) embeds `iota_stronghold` (an encrypted file-based vault keyed via Argon2). It does **not** use iOS Keychain or Android Keystore.
  - [`tauri-plugin-biometric`](https://github.com/tauri-apps/plugins-workspace/blob/v2/plugins/biometric/ios/Sources/BiometricPlugin.swift) wraps `LAContext` / `BiometricPrompt` authentication prompts only; it does not store or sign with keys.
- **Verified (Apple & Android primary cryptographic limits for ADR 0011 Ed25519 keys):**
  - **iOS Secure Enclave does not support Ed25519:** Apple's Secure Enclave (`kSecAttrTokenIDSecureEnclave` / `CryptoKit.SecureEnclave.P256`) supports **NIST P-256 only** ([Apple Developer Documentation: Protecting keys with the Secure Enclave](https://developer.apple.com/documentation/security/protecting-keys-with-the-secure-enclave), [CryptoKit `SecureEnclave`](https://developer.apple.com/documentation/cryptokit/secureenclave)). Ed25519 (`Curve25519.Signing.PrivateKey`) executes in software; the private key seed must be stored as an encrypted iOS Keychain item (`kSecClassGenericPassword` with `kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly` and optional biometric `SecAccessControl`), rather than inside Secure Enclave hardware.
  - **Android Keystore Ed25519:** Curve25519 / Ed25519 key generation in `AndroidKeyStore` was added in Android 12/13 (API 31–33 / KeyMint 2.0) ([Android Keystore System](https://developer.android.com/privacy-and-security/keystore)). StrongBox (`setIsStrongBoxBacked(true)`) support for Ed25519 is hardware-dependent and throws `StrongBoxUnavailableException` when unsupported, requiring a fallback to TEE-backed Keystore or a Keystore-backed AES-GCM wrapping key around an Ed25519 seed.
  - Either way, Tauri requires a custom Swift/Kotlin plugin (or Apple `security-framework` in Rust + Kotlin JNI on Android) to store and sign with **Device** keys natively.

#### Voice / microphone APIs
- **Verified (`wry` source):** Both platforms wire WebView `getUserMedia` permission requests:
  - iOS: [`wry_web_view_ui_delegate.rs`](https://github.com/tauri-apps/wry/blob/dev/src/wkwebview/class/wry_web_view_ui_delegate.rs) implements `webView:requestMediaCapturePermissionForOrigin:initiatedByFrame:type:decisionHandler:` (defaulting to `WKPermissionDecision::Grant` if no custom handler is installed; requires `NSMicrophoneUsageDescription` in `Info.plist`).
  - Android: [`RustWebChromeClient.kt`](https://github.com/tauri-apps/wry/blob/dev/src/android/kotlin/RustWebChromeClient.kt) intercepts `onPermissionRequest` and calls `activity.requestPermissions` for `Manifest.permission.RECORD_AUDIO` (requires declaring `RECORD_AUDIO` in `AndroidManifest.xml`).
- **Limitations for Stead's voice input / read-aloud:** Relying purely on WebView APIs gives no control over iOS `AVAudioSession` categories (Bluetooth HFP routing, ducking/mixing, background read-aloud audio, Lock Screen Now Playing controls), and Web Speech API (`SpeechRecognition`) is absent or restricted inside embedded mobile WebViews. Production-grade voice input and read-aloud (`SFSpeechRecognizer` / `AVAudioEngine` / `AVSpeechSynthesizer` on iOS; `SpeechRecognizer` / `AudioRecord` / `TextToSpeech` + foreground service on Android) requires custom Swift and Kotlin plugin code.

#### Background execution
- **Verified (Apple & Android platform limits):**
  - **iOS:** `WKWebView` JS execution, timers, and WebSockets suspend shortly after backgrounding; `UIApplication.beginBackgroundTask` grants at most ~30 seconds, and `BGTaskScheduler` runs opportunistically rather than keeping a socket alive ([Apple `BGTaskScheduler`](https://developer.apple.com/documentation/backgroundtasks/bgtaskscheduler)). Persistent live WebSockets cannot survive iOS backgrounding in either Tauri or a native Swift app; Stead's durable cursor-resume model (ADR 0011) + APNs push is the only viable path.
  - **Android:** WebView JS/timers are throttled in background and Doze mode. Maintaining an active connection or audio playback requires a native Kotlin `ForegroundService` (with a persistent notification), and until [`wry#1901`](https://github.com/tauri-apps/wry/issues/1901) is fixed, an Android WebView renderer OOM kill still terminates the whole app process including that foreground service.

#### Bottom line: how much custom Swift/Kotlin is needed anyway?
For Stead's stated Phase L4 mobile value bar (Map #728), **most native capabilities must be written and maintained in Swift and Kotlin as custom Tauri plugins** (remote push + actionable replies, Live Activities + Widget Extension, App Intents, `WatchConnectivity`, Keychain/Keystore **Device** key management, native voice/audio session, Share Sheet, and any Android foreground service or safe-area/keyboard fallback). Tauri supplies the WebView shell, Rust FFI scaffolding, and ~6 utility plugins (haptics, deep-link, QR scanner, biometric prompt, clipboard, file dialog), rather than eliminating Swift/Kotlin maintenance.

---

## 3. Rust ↔ WebView bridge vs. `packages/client` over `wss://`

### How Tauri v2 IPC and `Channel` actually work under the hood
Verified directly in [`tauri-apps/tauri` `crates/tauri/src/ipc/channel.rs`](https://github.com/tauri-apps/tauri/blob/tauri-v2.13.1/crates/tauri/src/ipc/channel.rs) and [`crates/tauri/src/ipc/protocol.rs`](https://github.com/tauri-apps/tauri/blob/tauri-v2.13.1/crates/tauri/src/ipc/protocol.rs):

- **Ordering:** `Channel<TSend>` assigns a monotonic `AtomicUsize` index to every message and buffers out-of-order arrivals on the JS side so `onmessage` runs strictly in send order.
- **Two delivery paths based on payload size (`channel.rs:34-46, 295-330`):**
  1. **Small JSON (`< 8 KiB` macOS/iOS/Linux; `< 64 KiB` Android/Windows):** Sent directly via `webview.eval(...)` with the JSON literal embedded in JS.
  2. **Small Raw binary (`InvokeResponseBody::Raw(Vec<u8>)` under `1 KiB` macOS/iOS/Linux; under `16 KiB` Android/Windows):** Serialized via **`serde_json::to_string(&bytes)` into a JSON array of decimal integers** and passed through `webview.eval("...new Uint8Array([...]).buffer...")`!
  3. **Payloads at or above those thresholds (JSON or Raw):** Stored in an in-memory `ChannelDataIpcQueue` in Rust, after which Rust calls `webview.eval(...)` to invoke `plugin:__TAURI_CHANNEL__|fetch` — triggering an asynchronous custom-protocol HTTP `POST`/`fetch` round-trip from JS back into Rust to retrieve `application/json` or `application/octet-stream` (`ArrayBuffer`).

### Comparison for Stead's wire traffic

Stead's wire protocol (ADR 0011) uses JSON control frames for **Thread log** snapshots/entries and binary frames (`4-byte big-endian streamId + raw PTY bytes`, capped at 16 MiB) for **Terminals** ([`packages/client/src/codec.ts`](https://github.com/soodoh/stead/blob/main/packages/client/src/codec.ts)).

| Dimension | Option A: Rust `stead-client` → Tauri IPC/`Channel` → WebView | Option B: `packages/client` directly over `wss://` in WebView |
| --- | --- | --- |
| **Thread log JSON frames** | Double JSON work: Steady JSON → Rust `serde_json` deserialize (`stead-protocol`) → `serde_json` re-serialize → `webview.eval` or `eval`+`fetch` → JS `JSON.parse` → React state. | Single native JS `JSON.parse` directly from the WebSocket `message` event into `ThreadLogCache` (`useSyncExternalStore` in [`packages/client/src/cache.ts`](https://github.com/soodoh/stead/blob/main/packages/client/src/cache.ts)). |
| **Terminal binary frames** | Interactive PTY output is mostly small chunks (<1 KiB on macOS/iOS/Linux, <16 KiB on Android), which hit the **`serde_json` integer-array + `eval` path** in `channel.rs`! Large redraws incur an `eval` + `fetch` round-trip. Each keystroke also crosses `invoke` (JS → Rust). | Native `WebSocket` binary `ArrayBuffer` / `Uint8Array` directly in JS with zero IPC bridge overhead. (Note: `packages/client/src/codec.ts` already encodes/decodes binary stream frames and `terminal_resync`, though [`packages/client/src/client.ts`](https://github.com/soodoh/stead/blob/main/packages/client/src/client.ts) does not yet expose `attachTerminal` / `terminalInput` helpers, whereas [`crates/stead-client/src/lib.rs`](https://github.com/soodoh/stead/blob/main/crates/stead-client/src/lib.rs) already does.) |
| **Origin & Steady `allowed_origins`** | No browser `Origin` header required; Rust connects directly. | WebView sends its custom protocol origin (verified in [`tauri/src/protocol/mod.rs`](https://github.com/tauri-apps/tauri/blob/tauri-v2.13.1/crates/tauri/src/protocol/mod.rs)): **`tauri://localhost`** on macOS/iOS/Linux, **`http://tauri.localhost`** by default on Android/Windows, or **`https://tauri.localhost`** (`useHttpsScheme: true`) / **`https://<androidTauriProtocolHostname>`** (`tauri-v2.13.1`). **Steady**'s `[web] allowed_origins` (ADR 0011) must allow these origins (or exempt paired-key auth). |
| **Android Secure Context (`crypto.subtle`)** | Signing happens in Rust/Keystore; webview secure context not needed for crypto. | **Gotcha (`wry#1710`):** Default `http://tauri.localhost` on Android is **not** a Secure Context ([`tauri-apps/wry#1710`](https://github.com/tauri-apps/wry/issues/1710)), blocking `crypto.subtle` and `SharedWorker`. Requires `useHttpsScheme: true` (or `androidTauriProtocolHostname`), which also enforces `wss://` (blocking cleartext `ws://`, consistent with ADR 0011 for remote **Routes**). |
| **Local Unix socket & SSH Routes** | **Supported** (desktop macOS/Linux): `stead-client` already connects to Unix sockets (`Connection::unix`) and can host SSH bridges and `HTTPS_PROXY`/`NO_PROXY` overrides (ADR 0011). | **Not possible** from WebView JS (no Unix sockets, no SSH subprocess, no custom proxy overrides). |
| **Keychain / Keystore signing** | Native in Rust / Swift / Kotlin plugin. | **Hybrid works cleanly:** `packages/client` can run `wss://` directly and call one Tauri `invoke("sign_auth_challenge", ...)` per connection handshake — keeping keys in Keychain/Keystore without pushing streaming frames through `Channel`. |
| **Headless background actions (notification replies)** | Rust / native client can answer **Needs you** without booting the WebView. | Unavailable when the WebView is not running; background notification actions still need a native/Rust network path. |

*(Throughput/latency numbers for sustained PTY streaming over Tauri `Channel` vs. WebView `WebSocket` on mobile hardware were **not** benchmarked empirically here; the structural costs above are verified from `channel.rs` source.)*

---

## 4. Desktop + Web UI sharing (`packages/web`)

### Current state in Stead
- [`packages/web`](https://github.com/soodoh/stead/tree/main/packages/web) is currently a minimal scaffold (`src/main.ts` is `export {};`, built with `bun build ./src/index.html --outdir dist`; React, Tailwind, and shadcn/ui have not been added yet because M4 has not landed).
- [`packages/client`](https://github.com/soodoh/stead/tree/main/packages/client) already exports `ThreadLogCache` implementing an `ExternalStore` interface (`subscribe` + referentially stable `getSnapshot`, including per-**Thread** `.thread(threadId)` slices) designed explicitly for React's `useSyncExternalStore` with zero React dependency ([`packages/client/src/cache.ts`](https://github.com/soodoh/stead/blob/main/packages/client/src/cache.ts)).

### What shares cleanly
- Core React UI components built for ADR 0013's `packages/web` (Tailwind + shadcn/ui): **Thread** list, conversation **View** items, **Needs you** approval/question/**Secret request** cards, Markdown/code/diff rendering, **Draft** composer logic, and `packages/client` state folding (`ThreadLogCache`).
- If `packages/web` isolates platform capabilities behind a small adapter interface (transport/dialer, key signer/store, router, notification/deep-link bridge, haptics/share), the view layer can be reused across Steady's embedded web UI, Tauri desktop, and Tauri mobile.

### What has to diverge

| Area | Steady-served web UI (ADR 0013) | Tauri desktop (macOS / Linux) | Tauri mobile (iOS / Android) |
| --- | --- | --- | --- |
| **Serving & routing** | Served from `/` by **Steady** over HTTPS; `BrowserRouter` paths work directly with Declarative Web Push `navigate` URLs (iOS 18.4+). | Static bundled assets under `tauri://localhost`; needs SPA history fallback or hash/memory routing + `tauri-plugin-deep-link`. | Static bundled assets (`tauri://localhost` on iOS, `https://tauri.localhost` or custom host on Android) + Universal Links / App Links via `tauri-plugin-deep-link`. |
| **Device key storage & pairing** | Non-extractable WebCrypto Ed25519 key in IndexedDB (`navigator.storage.persist()`). | OS keyring / Keychain (macOS), Secret Service (Linux), or local Unix socket / SSH (no pairing needed per ADR 0011). | iOS Keychain / Android Keystore via custom Swift/Kotlin plugin + QR code scanning (`tauri-plugin-barcode-scanner`). **Do not rely on WebView IndexedDB:** changing `useHttpsScheme` or `androidTauriProtocolHostname` silently orphans IndexedDB/localStorage ([`config.rs`](https://github.com/tauri-apps/tauri/blob/tauri-v2.13.1/crates/tauri-utils/src/config.rs)), and native notification handlers cannot read WebView IndexedDB. |
| **Layout & interaction chrome** | Responsive mobile-first PWA (v1: **Needs you**, **Thread** list, conversation; **Terminals**/diffs deferred to L1). | Multi-pane layout, sidebar, keyboard-first shortcuts, **Tabs** and **Panes** for **Terminals**, hover tooltips/popovers. | Single-column stack navigation, bottom sheets/drawers, 44pt+ touch targets, safe-area insets, software-keyboard-aware composer; hover-based shadcn/ui popovers/tooltips need touch variants. |
| **Window chrome & OS integration** | Browser tab or standalone Home Screen web app. | System tray (`tray-icon`), native macOS menu bar (`muda`), `titleBarStyle: "Overlay"` / custom titlebar (`decorations: false`), `tauri-plugin-single-instance`, `tauri-plugin-window-state`, `tauri-plugin-autostart`, local `steady` auto-start. Note open Linux bug [`tauri#16266`](https://github.com/tauri-apps/tauri/issues/16266): undecorated windows (`decorations: false`) cannot be edge-resized on Linux GTK/WebKitGTK. | Fullscreen single-webview mobile chrome; no multi-window (though iOS multi-window support was closed in `#12142`), no tray/menu bar. |
| **WebView engine matrix** | User's Safari / Chrome / Firefox. | **macOS:** `WKWebView`. **Linux:** `WebKitGTK 4.1` (distinct port from Apple WebKit; recurring Wayland/NVIDIA/DMA-BUF blank-window / protocol-error-71 issues often worked around by setting `WEBKIT_DISABLE_DMABUF_RENDERER=1` before WebView init). | **iOS:** `WKWebView`. **Android:** `Android System WebView` (Chromium). Three distinct engines to test CSS, fonts, scroll, and WebSocket behavior against. |

---

## 5. License & toolchain footprint

### License compatibility with `deny.toml` (ADR 0009)
Stead is dual-licensed `MIT OR Apache-2.0` (ADR 0009) and [`deny.toml`](https://github.com/soodoh/stead/blob/main/deny.toml) allows `MIT`, `Apache-2.0`, `BSD-2-Clause`, `BSD-3-Clause`, `ISC`, `Zlib`, `Unicode-3.0`, `MPL-2.0`, and `CC0-1.0` (denying GPL, LGPL, and AGPL).

- **Verified (crates.io metadata, Dec 2026):**
  - `tauri` (`2.13.1`), `wry` (`0.58.2`), `muda` (`0.22.3`), `tray-icon` (`0.29.0`), `jni` (`0.22.5`), `swift-rs` (`1.0.9`), and official plugins (`tauri-plugin-notification`, `haptics`, `biometric`, `stronghold`, `deep-link`, `websocket`): **`Apache-2.0 OR MIT`** (or `MIT OR Apache-2.0`).
  - `tao` (`0.38.0`), `iota_stronghold` (`2.1.0`): **`Apache-2.0`**.
  - `gtk` (`0.19.0`), `webkit2gtk` (`3.1.0`), `webkit2gtk-sys` (`3.1.0`), `soup3` (`0.9.0`), `objc2` (`0.6.5`): **`MIT`**.
  - `ring` (`0.17.14`, optional mobile TLS in `tauri`): **`Apache-2.0 AND ISC`** (both allowed by `deny.toml`).
- **Unverified (transitive graph):** Running `cargo deny check licenses` against a fully resolved `Cargo.lock` containing `tauri` + desktop/mobile targets + plugins was **not** performed in this workspace. Any transitive crate using a non-listed license (e.g., `BSL-1.0`, `CDLA-Permissive-2.0`, `OpenSSL`, `bzip2-1.0.6`) would need explicit review before adding to `Cargo.lock`.
- **Verified (Linux LGPL system libraries & `musl` incompatibility):**
  - Although the Rust binding crates (`gtk`, `webkit2gtk-sys`, `soup3`, `tray-icon`) are MIT/Apache-2.0, on Linux they **dynamically link** at runtime against LGPL-2.0 / LGPL-2.1 system libraries (`libwebkit2gtk-4.1`, `libgtk-3`, `libsoup-3.0`, `libayatana-appindicator3`). Dynamic linking against OS-provided LGPL libraries is standard and compatible with MIT/Apache-2.0 binaries, **but** it requires **glibc** (`x86_64-unknown-linux-gnu` / `aarch64-unknown-linux-gnu`).
  - **Conflict with Stead's `deny.toml` and ADR 0016:** Stead's [`deny.toml`](https://github.com/soodoh/stead/blob/main/deny.toml) checks `[graph] targets = ["x86_64-unknown-linux-gnu", "x86_64-unknown-linux-musl", "aarch64-unknown-linux-musl", "aarch64-apple-darwin"]` with `all-features = true`, and CI runs `mise run check:test-musl` ([`.github/workflows/ci.yml`](https://github.com/soodoh/stead/blob/main/.github/workflows/ci.yml)). A Tauri desktop crate **cannot** compile for Linux `musl` targets and cannot ship as Stead's single static musl archive (ADR 0016); it would need to live outside the musl workspace build/check graph (e.g., separate Cargo workspace or excluded member) and ship distro-dependent packages (`.deb`, `.rpm`, `.AppImage`) or Flatpak.
  - **ADR 0014 boundary compatibility:** Because `stead-client` and `stead-protocol` have zero daemon/harness dependencies (ADR 0014), a Tauri app crate could depend on them cleanly without violating workspace dependency direction.

### Toolchain & CI overhead
Verified from [Tauri v2 prerequisites docs](https://v2.tauri.app/start/prerequisites/) and Tauri's own CI workflows ([`test-android.yml`](https://github.com/tauri-apps/tauri/blob/dev/.github/workflows/test-android.yml), [`test-api-e2e-mobile.yml`](https://github.com/tauri-apps/tauri/blob/dev/.github/workflows/test-api-e2e-mobile.yml)):

- **iOS:**
  - Requires a **macOS host** with full **Xcode**, iOS SDK, XcodeGen (invoked by `tauri ios`), and Rust targets `aarch64-apple-ios` (device) + `aarch64-apple-ios-sim` (simulator).
  - Running iOS builds/tests in GitHub Actions requires `macos-latest` runners, which Stead's [`.github/workflows/ci.yml`](https://github.com/soodoh/stead/blob/main/.github/workflows/ci.yml) already explicitly gates behind `os_paths` because *"GitHub's macOS runners are scarce, and a PR can't merge while its job waits for one."*
  - Physical device distribution (beyond 7-day free personal-team sideloading), TestFlight, App Store, and APNs all require a paid **Apple Developer Program** account ($99/yr) plus code-signing certificates and provisioning profiles in CI.
- **Android:**
  - Requires **JDK** (Tauri's own CI pins Temurin 25), **Android SDK** (`compileSdk = 37`, Build-Tools, Platform-Tools), **Android NDK** (r28+/r29 — required for Google Play's 16 KB memory page-size alignment), **Gradle**, and up to 4 Rust Android targets (`aarch64-linux-android`, `armv7-linux-androideabi`, `i686-linux-android`, `x86_64-linux-android`).
  - Unlike iOS, Android builds run on **`ubuntu-latest`** GitHub runners using the preinstalled `ANDROID_NDK_LATEST_HOME` (verified in `tauri-apps/tauri`'s `test-android.yml`), though Gradle + multi-ABI Rust cross-compilation adds substantial CI time and cache footprint. Google Play publishing requires a $25 developer account and release keystore management.
- **Linux desktop:**
  - Requires `libwebkit2gtk-4.1-dev`, `libayatana-appindicator3-dev`, `librsvg2-dev`, and `libssl-dev` on dev machines and Linux CI runners (`ubuntu-latest`).
- **Local dev ergonomics:** `mise.toml` currently pins only `rust`, `zig`, and `bun`. Adding Tauri mobile introduces Xcode, Android SDK/NDK, JDK, Gradle, and CocoaPods/XcodeGen outside `mise`'s clean reproducible toolchain.

---

## Summary of verified vs. unverified items

- **Verified from primary sources (code, specs, official docs, issue trackers):**
  - `wry` iOS `scrollView.setBounces(false)`, macOS-only `setAllowsBackForwardNavigationGestures`, `WryWebView::input_accessory_view`, `WKUIDelegate` media capture permissions, and `WryNavigationDelegate` process-termination hook.
  - `tauri` `v2.13.1` `disableInputAccessoryView`, `with_input_accessory_view_builder`, default `webview.reload()` on `webViewWebContentProcessDidTerminate`, `Channel` JSON-array-in-`eval` (<1 KiB / <16 KiB raw) and `eval`+`fetch` (>= threshold) internals, custom protocol origins (`tauri://localhost`, `http(s)://tauri.localhost`, `androidTauriProtocolHostname`), and Android `enableEdgeToEdge()` / `compileSdk = 37` template.
  - Open upstream bugs: `wry#1901` (Android `onRenderProcessGone` unhandled), `wry#1710` (Android `http://tauri.localhost` non-secure context), `tauri#15367` (iPadOS half-width after background), `tauri#10631` (`visualViewport` keyboard height), `tauri#7868` (Android keyboard overlay/push), `tauri#16266` (Linux undecorated resize).
  - Official plugin inventory (30 plugins) and `tauri-plugin-notification` `v2.8.1` local-only implementation (including the iOS `notificationsMap[request.identifier]!` force-unwrap), `tauri-plugin-stronghold` file-vault design, `tauri-plugin-biometric` prompt-only scope, and `tauri-plugin-haptics` implementation.
  - Platform cryptography/browser specs: Apple Secure Enclave P-256-only limit, Android Keystore Ed25519 API 31–33 / StrongBox fallback, WebKit Bug 259770 (`interactive-widget` landing in iOS 27.3), Android WebView window-insets rollout (M136/M139/M144).
  - Crates.io SPDX licenses for core Tauri/WRY/Tao/GTK/plugin crates and Stead's `deny.toml` / `ci.yml` / `crates/stead-client` / `packages/client` / `packages/web` codebase state.
- **Unverified (would require prototype/hardware testing if Tauri is shortlisted in #735):**
  - Real-device cold-start latency, RAM usage, scrolling smoothness, and IPA/APK bundle sizes of a React + shadcn/ui Stead build on physical iOS and Android devices.
  - Empirical throughput/latency benchmarks of `Terminal` PTY output over Tauri `Channel<InvokeResponseBody::Raw>` vs. direct `wss://` `WebSocket` on mobile hardware.
  - Full `cargo deny check licenses` output on a resolved `Cargo.lock` with `tauri` + mobile/desktop plugins enabled.
  - Real-device behavior of `interactive-widget=resizes-content` on iOS 27.3+ inside `WKWebView` vs. Safari.
