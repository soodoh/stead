# Native Mobile Push, Live Activities, Apple Watch, and Sideloading Without a Relay

Research note for [Wayfinder map #728](https://github.com/soodoh/stead/issues/728), resolving [ticket #731](https://github.com/soodoh/stead/issues/731). Investigates primary sources for native iOS and Android push notifications, Live Activities, Apple Watch interaction, free-tier sideloading constraints, direct vs. relay architectures, and Rust crate licensing against Stead's [`deny.toml`](../deny.toml).

> **Scope note:** This document reports verified primary-source facts, trade-offs, and unverified empirical items. Architectural decisions belong to the downstream grilling tickets (#732, #734). All domain terms follow [`GLOSSARY.md`](../GLOSSARY.md).

---

## Executive Summary

1. **Free Apple ID / sideloading cannot receive real APNs remote pushes on a physical iPhone.** TestFlight requires the paid Apple Developer Program ($99/yr), and free Apple ID provisioning profiles (Xcode Personal Team, AltStore, SideStore) omit the `aps-environment` entitlement (as well as App Groups). No legitimate stock-iOS workaround delivers real remote native push alerts without a paid membership.
2. **A surprising amount *can* be tested for free before paying $99/yr:** simulated remote pushes in iOS Simulator (`xcrun simctl push` / drag-and-drop `.apns`), local `UNUserNotificationCenter` notifications with actionable buttons and quick reply on a physical iPhone (including background delivery to **Steady** over Tailscale and Apple Watch mirroring), and local `ActivityKit` Live Activities (`pushType: nil`) on a physical iPhone.
3. **Direct APNs from a self-hosted Steady works with zero cloud relay for a personal / self-built app.** **Steady** signs ES256 JWTs using the owner's `.p8` key and posts HTTP/2 requests directly to Apple (`api.push.apple.com:443`), covering standard alerts, actionable button categories, and Live Activities (`apns-push-type: liveactivity`, including iOS 17.2+ push-to-start).
4. **Actionable button taps execute in the background via the main app's `UNUserNotificationCenterDelegate`**, not `UNNotificationServiceExtension`. Key traps: the **Device**'s Ed25519 key in Keychain must use `kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly` (or require unlock via `.authenticationRequired`), and Tailscale's `NEPacketTunnelProvider` wake latency from deep sleep needs empirical testing on hardware.
5. **Apple Watch mirrors iOS actionable notifications and watchOS 11 Live Activities with zero watchOS app code.** Non-foreground action buttons tapped on the Watch route back through the paired iPhone (which is also necessary for tailnet-only **Steady** instances, because Tailscale has no watchOS client).
6. **Public App Store / Google Play distribution requires a relay boundary.** Neither an Apple `.p8` team key nor a Firebase service account key can be shipped to users' **Steady** instances. A clean Rust `PushSink` trait separates `DirectApns` / `UnifiedPush` (self-hosted, relay-free) from `RelayPush` (public apps, optionally E2E-encrypted for standard alerts via `UNNotificationServiceExtension`, though Live Activity pushes bypass NSE).
7. **On Android, UnifiedPush (e.g., self-hosted `ntfy` distributor) eliminates both Google/FCM and any Stead-hosted relay**, and speaks standard Web Push (RFC 8030 / RFC 8291), reusing the same push protocol **Steady** already needs for ADR 0013. FCM remains the reliable low-battery option for Google Play users (via relay for public apps, or direct with a personal Firebase project for self-built APKs).

---

## 1. Testing Without a Paid Apple Developer Account (Sideloading, AltStore, SideStore, TestFlight)

### 1.1 Hard gates that require paid Apple Developer Program membership ($99/yr)

| Capability / Feature | Free Apple ID (Personal Team / AltStore / SideStore) | Paid Apple Developer Program ($99/yr) | Primary Source |
| :--- | :--- | :--- | :--- |
| **TestFlight beta distribution** | **No.** No App Store Connect access; local install only. | **Yes.** Internal & external testers (up to 10,000 external). | [Compare Memberships](https://developer.apple.com/support/compare-memberships/), [TestFlight](https://developer.apple.com/testflight/) |
| **Push Notifications (`aps-environment`)** | **No.** Provisioning profiles omit `aps-environment`; real APNs registration fails on device. | **Yes.** Full APNs sandbox & production access, `.p8` auth keys. | [Supported Capabilities (iOS)](https://developer.apple.com/help/account/reference/supported-capabilities-ios/), [`aps-environment`](https://developer.apple.com/documentation/bundleresources/entitlements/aps-environment) |
| **APNs `.p8` auth key generation** | **No.** No access to Certificates, Identifiers & Profiles portal. | **Yes.** Up to 2 active `.p8` keys per Team ID. | [Establishing a token-based connection to APNs](https://developer.apple.com/documentation/usernotifications/establishing-a-token-based-connection-to-apns) |
| **App Groups** (shared container between App, NSE, Widget) | **No.** Restricted to paid ADP / Enterprise memberships. | **Yes.** | [Supported Capabilities (iOS)](https://developer.apple.com/help/account/reference/supported-capabilities-ios/) |
| **Live Activities via APNs (`pushType: .token`, push-to-start)** | **No.** Requires Push Notifications entitlement (`aps-environment`). | **Yes.** | [Starting and updating Live Activities with ActivityKit push notifications](https://developer.apple.com/documentation/activitykit/starting-and-updating-live-activities-with-activitykit-push-notifications) |
| **On-device signing expiry & limits** | **7-day expiry**, **3 active sideloaded apps** max, **10 App IDs per 7-day rolling window** (each extension consumes an App ID). | **1-year** Ad Hoc / development profiles, no 3-app cap (TestFlight builds last 90 days). | [AltStore FAQ](https://faq.altstore.io/), [SideStore FAQ](https://docs.sidestore.io/docs/faq) |

**Why AltStore and SideStore do not bypass APNs restrictions:** AltStore and SideStore sign `.ipa` binaries using the user's own Apple ID to generate personal free-tier development certificates and provisioning profiles ([AltStore FAQ](https://faq.altstore.io/), [SideStore FAQ](https://docs.sidestore.io/docs/faq)). Because Apple's provisioning server refuses to sign the `aps-environment` entitlement for free Apple IDs, sideloading via AltStore or SideStore enforces the exact same Apple limits: no APNs remote push delivery, 7-day re-signing, 3 active apps (with AltStore/SideStore itself taking 1 slot, leaving 2 slots), and 10 rolling App IDs per 7 days (a main app + Live Activity Widget Extension consumes 2 App IDs).

### 1.2 What *can* be tested for free before paying $99/yr

Before paying for an Apple Developer account, the owner can validate almost the entire UX, notification action flow, and Live Activity UI for free:

1. **Simulated remote pushes in iOS Simulator (`xcrun simctl push`):**
   - Works with **no Apple Developer account** and **no `aps-environment` entitlement**.
   - Run `xcrun simctl push booted <bundle-id> payload.apns` (or include `"Simulator Target Bundle": "<bundle-id>"` in the JSON and drag-and-drop the `.apns` file onto the Simulator window) ([Sending push notifications using command-line tools](https://developer.apple.com/documentation/usernotifications/sending-push-notifications-using-command-line-tools)).
   - Exercises alert banners, custom `aps.category` actionable buttons, quick-reply inputs, `userInfo` parsing, deep linking into a **Thread** or **Needs you** item, and `UNUserNotificationCenterDelegate` callbacks.
   - **Important nuance on Apple Silicon Simulator real APNs:** Starting with Xcode 14 / macOS 13 / iOS 16 on Apple Silicon (or T2) Macs, iOS Simulator supports real APNs sandbox device tokens (`api.sandbox.push.apple.com`) and can even run `UNNotificationServiceExtension` ([Xcode 14 Release Notes](https://developer.apple.com/documentation/xcode-release-notes/xcode-14-release-notes)). However, sending real APNs pushes to Simulator still requires a paid account's `.p8` key and `aps-environment` capability — so it helps test APNs *after* enrolling without a physical iPhone, not *before* enrolling.
2. **Local `UNUserNotificationCenter` notifications with actionable buttons on a physical iPhone:**
   - Local notifications require **no APNs entitlement** and work under a free Xcode Personal Team.
   - An app signed with a free Apple ID can register `UNNotificationCategory`, `UNNotificationAction` (Approve / Deny), and `UNTextInputNotificationAction` (quick reply), schedule a local notification (e.g., triggered 5 seconds later or from an open foreground WebSocket to **Steady**), lock the phone, and test:
     - Lock Screen banner & button presentation,
     - Face ID / passcode prompting (`.authenticationRequired`),
     - Background wake into `userNotificationCenter(_:didReceive:withCompletionHandler:)`,
     - Calling **Steady** over Tailscale from the background handler,
     - Automatic notification mirroring and action execution on a paired Apple Watch!
3. **Local Live Activities (`ActivityKit`) on a physical iPhone:**
   - Both the main app target and its Widget Extension target can be signed with a free Personal Team (consuming 2 of the 10 rolling App IDs) with `NSSupportsLiveActivities = YES` in `Info.plist`.
   - Calling `Activity.request(attributes:content:pushType: nil)` starts a Live Activity locally without needing `aps-environment` ([`Activity.request(attributes:content:pushType:)`](https://developer.apple.com/documentation/activitykit/activity/request(attributes:content:pushtype:))). Updates and dismissal work locally while the app runs in the foreground (e.g., driven by a live **Steady** WebSocket stream), letting the owner verify Dynamic Island, Lock Screen, and watchOS 11 Smart Stack layouts before paying.
   - Passing `pushType: .token` or observing `pushToStartTokenUpdates` fails without `aps-environment`.
   - Note: Because free Personal Teams cannot use App Groups, local testing must pass state through `ActivityKit` (`ActivityAttributes` / `ContentState`) directly rather than a shared App Group container.

### 1.3 Are there any legitimate stock-iOS workarounds for real remote push without paying?

**No** — none reproduces native remote push notifications on stock iOS:

- **Home Screen Web Push / Declarative Web Push (iOS 18.4+):** Free, no APNs key, no relay — this is already Stead's v1 phone client architecture ([ADR 0013](../docs/adr/0013-steady-serves-an-optional-web-ui-and-sends-web-push.md)). It does not support actionable buttons, Live Activities, or a watchOS app, and `WKWebView` inside a native/Tauri app cannot receive Web Push.
- **Third-party push apps (`ntfy`, Pushover) via webhook:** Works for free (already a fallback in ADR 0013), but notifications arrive in a separate app with no Stead native UI, no Live Activities, and no Stead **Device**-key-signed action buttons.
- **`BGAppRefreshTask` (background polling):** Explicitly opportunistic and scheduled by iOS heuristics (battery, thermal state, Low Power Mode, learned app-open times); delays range from minutes to many hours with a ~30-second runtime cap ([`BGAppRefreshTask`](https://developer.apple.com/documentation/backgroundtasks/bgapprefreshtask)). Unusable for real-time **Needs you** prompts.
- **Persistent background WebSocket / TCP socket:** Stock iOS suspends normal background apps and reclaims network sockets shortly after the user leaves the app.
- **PushKit VoIP push:** Requires paid membership anyway, and since iOS 13 Apple strictly requires reporting an incoming CallKit call (`reportNewIncomingCall`) on every VoIP push; failing to do so causes iOS to terminate the app and revoke future VoIP pushes ([`pushRegistry(_:didReceiveIncomingPushWith:for:completion:)`](https://developer.apple.com/documentation/pushkit/pkpushregistrydelegate/pushregistry(_:didreceiveincomingpushwith:for:completion:))).

---

## 2. Direct APNs From Steady (Personal / Self-Built App With Owner's `.p8` Key)

### 2.1 Direct HTTP/2 APNs delivery with `.p8` token-based authentication

A self-hosted **Steady** daemon can send APNs pushes **directly to Apple** with no third-party relay when the owner builds and signs the iOS app under their own paid Apple Developer Program account ([Setting up a remote notification server](https://developer.apple.com/documentation/usernotifications/setting-up-a-remote-notification-server)):

- **Endpoints:** `https://api.push.apple.com:443` (production — App Store, TestFlight, Ad Hoc) and `https://api.sandbox.push.apple.com:443` (development — Xcode debug builds and Apple Silicon Simulator). Port `2197` is also supported as an alternative to `443` ([Sending notification requests to APNs](https://developer.apple.com/documentation/usernotifications/sending-notification-requests-to-apns)).
- **Authentication (`.p8` ES256 JWT):**
  - Header: `{"alg": "ES256", "kid": "<10-char Key ID>"}`.
  - Claims: `{"iss": "<10-char Team ID>", "iat": <unix-seconds>}`.
  - Passed as `authorization: bearer <jwt>`.
  - **Lifecycle rules:** APNs rejects tokens older than **60 minutes** (`ExpiredProviderToken`) and rejects generating a new token **more than once every 20 minutes** on the same connection (`429 TooManyProviderTokenUpdates`) ([Establishing a token-based connection to APNs](https://developer.apple.com/documentation/usernotifications/establishing-a-token-based-connection-to-apns), [Handling notification responses from APNs](https://developer.apple.com/documentation/usernotifications/handling-notification-responses-from-apns)). **Steady** must cache the signed JWT in memory and rotate it roughly every 45–55 minutes.
  - **Key scope & longevity:** One `.p8` key works across both sandbox and production and across all apps under the Team ID, and never expires unless manually revoked (max 2 APNs keys per Team ID).
- **Required headers & limits:**
  - `apns-push-type`: `alert`, `background`, `liveactivity`, etc.
  - `apns-topic`: `<bundle-id>` for alerts/background; `<bundle-id>.push-type.liveactivity` for Live Activities.
  - `apns-priority`: `10` (immediate) or `5` (power-efficient; required for `background`).
  - `apns-collapse-id`: optional coalesce key, max **64 bytes** (replaces undelivered/displayed notification with matching ID).
  - **Payload cap:** **4,096 bytes** (4 KB) uncompressed JSON for alerts and Live Activities ([Sending notification requests to APNs](https://developer.apple.com/documentation/usernotifications/sending-notification-requests-to-apns)).

### 2.2 Actionable notification buttons (Approve / Deny / quick reply)

Actionable buttons are fully supported over direct APNs ([Declaring your actionable notification types](https://developer.apple.com/documentation/usernotifications/declaring-your-actionable-notification-types)):

- At launch, the iOS app registers `UNNotificationCategory` definitions with `UNUserNotificationCenter.current().setNotificationCategories(...)`, attaching:
  - `UNNotificationAction` buttons (e.g., `APPROVE`, `DENY`) with [`UNNotificationActionOptions`](https://developer.apple.com/documentation/usernotifications/unnotificationactionoptions):
    - `[]` (default): executes in the **background** without opening the app UI.
    - `.authenticationRequired`: prompts Face ID / passcode before running the action if the phone is locked (appropriate for **Needs you** approvals and **Secret requests**).
    - `.destructive`: renders with destructive red styling (e.g., Deny / Abort).
    - `.foreground`: launches the app into the foreground (Apple docs advise against setting this unless the user must interact with the full app UI; also degrades Apple Watch UX).
  - [`UNTextInputNotificationAction`](https://developer.apple.com/documentation/usernotifications/untextinputnotificationaction) for inline quick reply (e.g., answering a **Thread** question or steering a **Turn** from the Lock Screen or Watch).
- **Steady**'s APNs payload sets `"category": "<CATEGORY_ID>"` inside `aps` and includes opaque routing IDs (e.g., `environment_id`, `needs_you_id`, `thread_id`) in top-level custom JSON keys ([Generating a remote notification](https://developer.apple.com/documentation/usernotifications/generating-a-remote-notification)).

### 2.3 Live Activities (`apns-push-type: liveactivity`)

Direct APNs from **Steady** supports the full `ActivityKit` Live Activity lifecycle (e.g., showing active **Turns** / **Runs** or pending **Needs you** count on the Lock Screen and Dynamic Island) ([Starting and updating Live Activities with ActivityKit push notifications](https://developer.apple.com/documentation/activitykit/starting-and-updating-live-activities-with-activitykit-push-notifications), [Updating and ending your Live Activity with ActivityKit push notifications](https://developer.apple.com/documentation/activitykit/updating-and-ending-your-live-activity-with-activitykit-push-notifications)):

- **Token-based `.p8` auth is required** (`.p12` certificates are not supported for Live Activity pushes).
- **Headers:** `apns-push-type: liveactivity`, `apns-topic: <bundle-id>.push-type.liveactivity`, `apns-priority: 5` or `10`.
- **Two distinct token streams** (both separate from the app's main APNs device token):
  1. **Push-to-start token (iOS 17.2+):** Observed via [`Activity<Attributes>.pushToStartTokenUpdates`](https://developer.apple.com/documentation/activitykit/activity/pushtostarttokenupdates). **Steady** sends `"event": "start"` with `"attributes-type"`, `"attributes"`, `"content-state"`, `"timestamp"`, and optional `"alert"` to start a Live Activity remotely even when the app is terminated.
  2. **Per-activity update token (iOS 16.1+):** Once an activity is running (started locally or via push-to-start), the app observes [`activity.pushTokenUpdates`](https://developer.apple.com/documentation/activitykit/activity/pushtokenupdates-swift.property) and sends that activity-specific token to **Steady**. **Steady** sends `"event": "update"` or `"event": "end"` with monotonic Unix `timestamp`, `"content-state"`, and optional `"stale-date"` / `"dismissal-date"`.
- **System constraints** ([Displaying live data with Live Activities](https://developer.apple.com/documentation/activitykit/displaying-live-data-with-live-activities)):
  - **Duration:** Active for at most **8 hours**, then remains on the Lock Screen for up to **4 additional hours** (12 hours total) unless dismissed sooner.
  - **Payload size:** **4 KB** max for static + dynamic data.
  - **Update budget:** High-priority (`apns-priority: 10`) pushes are budgeted by iOS; opting into [`NSSupportsLiveActivitiesFrequentUpdates`](https://developer.apple.com/documentation/bundleresources/information-property-list/nssupportsliveactivitiesfrequentupdates) (`Info.plist`) raises the update budget (subject to a user-controllable toggle in iOS Settings).
- **Critical NSE limitation:** `UNNotificationServiceExtension` (`mutable-content: 1`) intercepts `alert` pushes only — it does **not** run for `apns-push-type: liveactivity` pushes ([Modifying content in newly delivered notifications](https://developer.apple.com/documentation/usernotifications/modifying-content-in-newly-delivered-notifications)). ActivityKit parses `aps.content-state` directly in the OS.

### 2.4 How an actionable button tap reaches Steady over Tailscale / HTTPS in the background

Understanding which iOS process runs is essential to avoid designing around the wrong extension:

- **Incoming push pre-processing (before display):** `UNNotificationServiceExtension` (NSE) runs *only* when `"mutable-content": 1` is set on an incoming `alert` push, to decrypt or enrich content before the banner appears (~30s wall time, tight ~24 MB memory cap) ([`UNNotificationServiceExtension`](https://developer.apple.com/documentation/usernotifications/unnotificationserviceextension)). **NSE never handles button taps.**
- **Custom expanded notification UI (optional):** [`UNNotificationContentExtension`](https://developer.apple.com/documentation/usernotificationsui/unnotificationcontentextension) renders custom UI on long-press and can optionally intercept or forward actions.
- **Button tap handling:** Tapping a non-foreground `UNNotificationAction` or `UNTextInputNotificationAction` wakes (or cold-launches) the **main iOS app in the background** and invokes [`userNotificationCenter(_:didReceive:withCompletionHandler:)`](https://developer.apple.com/documentation/usernotifications/unusernotificationcenterdelegate/usernotificationcenter(_:didreceive:withcompletionhandler:)) ([Handling notifications and notification-related actions](https://developer.apple.com/documentation/usernotifications/handling-notifications-and-notification-related-actions)).

**Background execution & networking constraints when calling Steady:**

1. **Execution time budget:** The app must execute the action and call `completionHandler()` promptly. Apple documents a short background runtime budget (~30 seconds for notification/background callbacks; apps can guard async work with [`beginBackgroundTask(withName:expirationHandler:)`](https://developer.apple.com/documentation/uikit/uiapplication/beginbackgroundtask(withname:expirationhandler:)) or hand off an HTTP upload to [`URLSessionConfiguration.background(withIdentifier:)`](https://developer.apple.com/documentation/foundation/urlsessionconfiguration/background(withidentifier:))).
2. **Protocol trade-off (WebSocket vs. HTTP):** Stead's ADR 0011 wire protocol uses WebSocket (`wss://`) with an Ed25519 challenge-response handshake in the first frame and client request IDs for deduplication ([ADR 0011](../docs/adr/0011-our-own-wire-protocol-shared-rust-and-typescript-clients-and-device-key-pairing.md)). Opening a `wss://` connection, completing the challenge-response, sending one mutating request, and waiting for the ack normally completes in well under a second when the network is warm — fitting comfortably inside `didReceive`. However, `URLSessionConfiguration.background` (which lets iOS retry out-of-process if the app is suspended mid-flight) only supports standard HTTP(S) transfers, not WebSockets.
3. **Keychain accessibility while locked:** The **Device**'s Ed25519 private key must be readable when `didReceive` fires. If stored with `kSecAttrAccessibleWhenUnlocked*`, any Lock Screen action without `.authenticationRequired` fails with `errSecInteractionNotAllowed` (`-25308`). Using `.authenticationRequired` on approve/deny actions forces device unlock first (stronger security for **Needs you** approvals); if any unauthenticated background action is desired, the key must use [`kSecAttrAccessibleAfterFirstUnlock`](https://developer.apple.com/documentation/security/ksecattraccessibleafterfirstunlock) (or `...ThisDeviceOnly`), which still fails before the first unlock after a reboot.
4. **Tailscale iOS VPN behavior:** Tailscale runs on iOS as a [`NEPacketTunnelProvider`](https://developer.apple.com/documentation/networkextension/nepackettunnelprovider) and enables baseline [VPN On Demand](https://tailscale.com/kb/1291/ios-vpn-on-demand) while active so the tunnel stays up or reconnects automatically across network transitions. When an iPhone wakes from prolonged idle sleep, WireGuard/DERP re-handshake and MagicDNS (`*.ts.net`) resolution can add latency before TLS connects. Exact cold-wake latency over Tailscale inside `didReceive` is **unverified empirically** (see Section 6).

### 2.5 Multiple Environments pushing directly vs. one hub Environment

APNs HTTP/2 imposes **no technical restriction** preventing multiple **Steady** instances from holding the same `.p8` key and pushing concurrently to the same iOS device token (each server maintains its own HTTP/2 connection and caches its own ES256 JWT). The choice is architectural, paralleling [ADR 0013](../docs/adr/0013-steady-serves-an-optional-web-ui-and-sends-web-push.md):

| Dimension | Every Environment pushes directly | One hub / notifying Environment (ADR 0013 pattern) |
| :--- | :--- | :--- |
| **Secret distribution** | `.p8` private key copied to every **Environment** (same secret-sprawl concern ADR 0013 flagged for VAPID). | `.p8` key lives on a single **Environment**. |
| **Badge accuracy** | APNs `badge` is an absolute integer, not a delta — independent **Environments** clobber each other's unread **Needs you** count. | Single **Environment** aggregates across subscribed Environments and sends one accurate `badge`. |
| **Live Activity coordination** | Conflicting `"event": "update"` / `"end"` pushes and per-activity token sync across machines. | One owner tracks the active Live Activity token and merges cross-Environment status cleanly. |
| **Availability / SPOF** | Each **Environment** delivers pushes independently even if another is offline. | If the notifying **Environment** is down, APNs pushes pause (mitigated by `ntfy` webhook fallback, as in ADR 0013). |
| **Cross-Device dismissal** | Requires each **Environment** to push silent withdrawal (`content-available: 1`, `apns-priority: 5`) for its own items. | Single coordinator can send `apns-push-type: background` (`content-available: 1`) so the iOS app calls `removeDeliveredNotifications(withIdentifiers:)` (subject to iOS silent-push throttling / Low Power Mode; [Pushing background updates to your app](https://developer.apple.com/documentation/usernotifications/pushing-background-updates-to-your-app)). |

---

## 3. Direct vs. Relay Boundary (If Publicly Published Later) & Rust Crates

### 3.1 Why a published App Store app cannot ship its `.p8` key to users' Steady instances

- An APNs `.p8` key is scoped to the developer's **entire Apple Team ID** (all apps under that team, max 2 keys per team) ([Establishing a token-based connection to APNs](https://developer.apple.com/documentation/usernotifications/establishing-a-token-based-connection-to-apns)). Embedding it in open-source **Steady** or distributing it to users would compromise push delivery for every app on the team, allow anyone to spam any user whose device token is exposed, and violate Apple's security model.
- Even legacy per-app `.p12` push certificates (which cannot be used for Live Activities anyway and expire annually) allow anyone who possesses the certificate to send forged alerts to any user of that bundle ID.
- The exact same constraint applies to Google Play / FCM: the Firebase project's OAuth2 service account key authenticates server pushes for the published app's package ID and cannot be distributed to end users ([Authorize send requests](https://firebase.google.com/docs/cloud-messaging/auth-server)).

### 3.2 Established self-hosted relay patterns & Stead's `direct` vs. `relay` boundary

Self-hosted ecosystems solve this by decoupling the user's server from vendor push credentials:

- **Matrix Push Gateway API / `sygnal`:** The mobile client registers its `pushkey` plus a Push Gateway URL with the homeserver; the homeserver POSTs events to the gateway (`/_matrix/push/v1/notify`), which holds the `.p8` / FCM credentials and forwards to APNs/FCM. For E2E-encrypted rooms, the homeserver sends a minimal "poke" or encrypted payload so the gateway never sees plaintext ([Matrix Push Gateway API](https://spec.matrix.org/latest/push-gateway-api/), [`matrix-org/sygnal`](https://github.com/matrix-org/sygnal)).
- **Home Assistant Companion:** The self-hosted HA instance POSTs to Home Assistant's stateless cloud push relay, which retains only routing tokens and daily rate-limit counters and drops message content immediately; Android also ships a Firebase-free minimal flavor ([HA Notification Details](https://companion.home-assistant.io/docs/notifications/notification-details/), [HA Android Flavors](https://companion.home-assistant.io/docs/core/android-flavors/)).

For **Steady**, a clean Rust boundary models push delivery as pluggable transports behind a single trait (e.g., `PushTransport` / `PushSink`), selected per registered **Device**:

1. **`DirectApns` (personal / self-built / BYOK):** **Steady** holds the owner's `.p8` key, Key ID, and Team ID, signs cached ES256 JWTs, and speaks HTTP/2 directly to Apple. Zero Stead-operated infrastructure.
2. **`UnifiedPush` / `WebPush` (Android relay-free & ADR 0013 web UI):** **Steady** sends RFC 8030 / RFC 8291 encrypted HTTP POSTs directly to the user's browser push service or Android UnifiedPush Distributor server (e.g., self-hosted `ntfy`).
3. **`RelayPush` (public App Store / Play Store or user-hosted relay):** **Steady** POSTs an opaque envelope to a configured relay URL (defaulting to a Stead-operated stateless relay for official store builds, or overridable to a self-hosted relay for forks).
   - **Privacy boundary:** For standard `alert` pushes, **Steady** can encrypt the notification title/body/metadata to the **Device**'s public key before POSTing to the relay; on iOS, a `UNNotificationServiceExtension` (`mutable-content: 1`) decrypts it locally before display, so neither the relay nor Apple sees **Thread** or **Needs you** plaintext.
   - **Live Activity caveat:** Because `apns-push-type: liveactivity` bypasses `UNNotificationServiceExtension`, any Live Activity sent through a relay exposes its `content-state` JSON to the relay (and Apple). In relay mode, Live Activities would either carry only non-sensitive metadata (e.g., active **Turn** / **Needs you** counts) or be restricted to direct / self-hosted-relay deployments.

### 3.3 Rust crate evaluation against `deny.toml`

Stead's [`deny.toml`](../deny.toml) enforces:
- **Allowed licenses:** `MIT`, `Apache-2.0`, `BSD-2-Clause`, `BSD-3-Clause`, `ISC`, `Zlib`, `Unicode-3.0`, `MPL-2.0`, `CC0-1.0` (GPL/LGPL/AGPL denied).
- **Sources:** crates.io only (no git dependencies, no wildcards).
- **Release targets:** `x86_64-unknown-linux-gnu`, `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl`, `aarch64-apple-darwin`.

Primary-source crate metadata queried from crates.io and upstream repositories:

| Crate | Latest Version | SPDX License | `deny.toml` Compatible? | Last Updated | Role & Technical Notes |
| :--- | :--- | :--- | :--- | :--- | :--- |
| [`apns-h2`](https://docs.rs/apns-h2/latest/apns_h2/) ([repo](https://github.com/threema-ch/apns-h2)) | `0.11.0` | `MIT` | **Yes** (default uses `aws-lc-rs` / `aws-lc-sys` whose SPDX expression is satisfied by `ISC` / `Apache-2.0` / `MIT` / `BSD-3-Clause`) | 2026-02-09 | Actively maintained by Threema (Rust edition 2024). Built on `hyper` 1.0 HTTP/2 + `rustls` 0.23. Has `PushType::LiveActivity`, custom `PayloadLike` trait (supports Live Activity `aps` fields cleanly), and built-in ES256 JWT caching in `Signer`. **Build caveat:** default `aws-lc-rs` feature compiles C/asm via `aws-lc-sys` (verify `aarch64-unknown-linux-musl` cross-compile in CI); optional `openssl` feature pulls OpenSSL. |
| [`a2`](https://docs.rs/a2/latest/a2/) ([repo](https://github.com/walletconnect/a2)) | `0.10.0` | `MIT` | **Yes** (`ring` is `Apache-2.0 AND ISC`) | 2024-05-05 | Older fork lineage of the same codebase; lags on `rustls` 0.22 and `base64` 0.21, less active than `apns-h2`. |
| Hand-rolled APNs HTTP/2 on `reqwest` (`0.13.5`) / `hyper` + [`p256`](https://docs.rs/p256/latest/p256/) (`0.14.0`) or [`jsonwebtoken`](https://docs.rs/jsonwebtoken/latest/jsonwebtoken/) (`12.0.0`) | `0.13.5` / `0.14.0` / `12.0.0` | `MIT OR Apache-2.0` / `Apache-2.0 OR MIT` / `MIT` | **Yes** | 2026-07 to 2026-11 | Direct APNs HTTP/2 is a single `POST /3/device/<token>` endpoint with ~5 headers and a cached 3-part ES256 JWT (~100–150 lines of Rust). Pure-Rust `p256` avoids C/OpenSSL signing dependencies entirely and gives full control over Live Activity payloads, `rustls` crypto provider (`ring` vs `aws-lc-rs`), and musl cross-builds. |
| [`web-push`](https://docs.rs/web-push/latest/web_push/) | `0.11.0` | `Apache-2.0` | **Yes** | 2025-02-22 | RFC 8030 / RFC 8291 / RFC 8292 Web Push client. Reusable for **both** ADR 0013 browser Web Push and Android UnifiedPush. |
| [`gcp_auth`](https://docs.rs/gcp_auth/latest/gcp_auth/) / `yup-oauth2` | `0.13.1` / `12.1.2` | `MIT` / `MIT OR Apache-2.0` | **Yes** | 2026-12 / 2026-01 | OAuth2 service-account token minting if **Steady** (or a relay) ever speaks directly to FCM HTTP v1. |

---

## 4. Apple Watch Interaction

### 4.1 What works automatically via iOS mirroring (no watchOS app required)

- **Automatic notification forwarding:** When the iPhone is locked/asleep and a paired Apple Watch is worn and unlocked, watchOS automatically displays notifications sent to the iOS app even when **no watchOS companion app exists** ([Apple Support: Notifications on Apple Watch](https://support.apple.com/en-us/108369), [watchOS Apps](https://developer.apple.com/documentation/watchos-apps)).
- **Actionable buttons & quick reply:** Custom `UNNotificationCategory` actions (`UNNotificationAction` such as Approve / Deny) and `UNTextInputNotificationAction` (dictation, Scribble, QWERTY keyboard on supported watches, or preset replies) automatically appear on the Apple Watch notification interface ([`UNNotificationCategory`](https://developer.apple.com/documentation/usernotifications/unnotificationcategory), [`UNNotificationAction`](https://developer.apple.com/documentation/usernotifications/unnotificationaction), [`UNTextInputNotificationAction`](https://developer.apple.com/documentation/usernotifications/untextinputnotificationaction)).
  - **Execution path:** When the user taps a non-foreground action button on Apple Watch (with no watchOS app), watchOS relays the response back to the paired iPhone app's `UNUserNotificationCenterDelegate` in the background, which then calls **Steady** over the iPhone's network/Tailscale tunnel.
  - **`.foreground` caveat:** Do **not** set `.foreground` on Approve / Deny actions; an Apple Watch cannot launch the iOS app UI on the wrist.
- **watchOS 11 / iOS 18 Smart Stack Live Activities:** Starting with watchOS 11 and iOS 18, iPhone Live Activities automatically surface in the Apple Watch Smart Stack with **zero watchOS app target**. The iOS Widget Extension can even supply a Watch-tailored layout using [`.supplementalActivityFamilies([.small])`](https://developer.apple.com/documentation/swiftui/widgetconfiguration/supplementalactivityfamilies(_:)) and reading `@Environment(\.activityFamily)`.

### 4.2 What requires a thin SwiftUI watchOS companion app (and the Tailscale constraint)

A thin SwiftUI watchOS target is only needed for:

1. **Custom rich notification layouts** (dynamic long-look notification interface via [`WKUserNotificationInterfaceController`](https://developer.apple.com/documentation/watchkit/wkuserNotificationInterfaceController) / SwiftUI `WKNotificationScene`) beyond the system's standard title/subtitle/body/attachment template.
2. **Standalone Watch UX:** Browsing the **Needs you** list or active **Threads** on the wrist, Watch complications / Smart Stack widgets, or independent APNs registration when the iPhone is out of range.

**Critical networking constraint for tailnet-only Steady setups:** Tailscale **does not have a watchOS client** (watchOS does not provide `NEPacketTunnelProvider` VPN support). Consequently, a standalone watchOS app *cannot* directly reach a tailnet-only **Steady** over `*.ts.net` when away from the iPhone — it must either relay actions through the paired iPhone (which automatic notification mirroring already does for free!) or connect to a publicly reachable HTTPS **Route** (e.g., Tailscale Funnel or reverse proxy with **Device**-key auth).

---

## 5. Android Push Without a Steady Relay (UnifiedPush vs. FCM)

### 5.1 UnifiedPush (with `ntfy` or another Distributor)

[UnifiedPush](https://unifiedpush.org/developers/spec/) is an open, decentralized push specification designed to avoid Google Play Services and app-developer relays:

- **How it works:**
  1. The user installs a **Distributor** app on Android (e.g., `ntfy`, Sunup, NextPush) connected to their preferred server (such as the user's own self-hosted `ntfy` server, which Stead already supports as a webhook fallback in ADR 0013) ([UnifiedPush Android Spec](https://unifiedpush.org/developers/spec/android/), [UnifiedPush ntfy Distributor](https://unifiedpush.org/users/distributors/ntfy/)).
  2. Stead's Android app registers with the Distributor via the UnifiedPush Android connector (`org.unifiedpush.android.connector`), receives an HTTP endpoint URL (e.g., `https://ntfy.example.com/up...`), and registers that endpoint + Web Push encryption keys with **Steady**.
  3. **Steady** sends standard **Web Push** HTTP POSTs conforming to [RFC 8030](https://datatracker.ietf.org/doc/html/rfc8030) with [RFC 8291](https://datatracker.ietf.org/doc/html/rfc8291) (`aes128gcm`) payload encryption (and optional [RFC 8292](https://datatracker.ietf.org/doc/html/rfc8292) VAPID) directly to the Distributor's endpoint ([UnifiedPush Spec](https://unifiedpush.org/developers/spec/)).
  4. The Distributor delivers the encrypted bytes to Stead's Android app via Android intents/broadcasts; Stead's app decrypts the payload and posts a native Android notification with `NotificationCompat.Action` buttons and `RemoteInput` inline quick reply ([Build a notification](https://developer.android.com/develop/ui/views/notifications/build-notification)).
- **Synergy with Stead:** Because UnifiedPush uses RFC 8030 + RFC 8291, **Steady**'s existing ADR 0013 Web Push sender can serve Android UnifiedPush with essentially zero new server protocol machinery — and the Distributor server cannot read **Thread** or **Needs you** plaintext.
- **Doze & battery trade-offs:** On a self-hosted `ntfy` server (or F-Droid build without Firebase), `ntfy` maintains a persistent WebSocket/HTTP stream via an Android foreground service ("Subscription Service" ongoing notification) and requires the user to exempt `ntfy` from Android battery optimizations to deliver instantly through [Doze mode](https://developer.android.com/training/monitoring-device-state/doze-standby) ([ntfy Phone Docs](https://docs.ntfy.sh/subscribe/phone/), [ntfy FAQ](https://docs.ntfy.sh/faq/)). Typical battery overhead is modest (~1%/day reported by `ntfy` docs), and OEM task killers (MIUI/OneUI/EMUI) may require manual auto-start configuration.

### 5.2 Firebase Cloud Messaging (FCM)

[FCM](https://firebase.google.com/docs/cloud-messaging/fcm-architecture) is Google's proprietary Android push transport:

- **API & auth:** Uses the **HTTP v1 API** (`POST https://fcm.googleapis.com/v1/projects/{project_id}/messages:send`) authenticated with short-lived OAuth 2.0 access tokens minted from a Google Cloud service account JSON (`https://www.googleapis.com/auth/firebase.messaging` scope) ([FCM Send Message](https://firebase.google.com/docs/cloud-messaging/send-message), [FCM Auth Server](https://firebase.google.com/docs/cloud-messaging/auth-server), [FCM HTTP v1 Reference](https://firebase.google.com/docs/cloud-messaging/http-server-ref)). Legacy static server keys are deprecated/removed.
- **Strengths:** High-priority FCM data messages reliably wake the app through Android Doze mode via Google Play Services' single shared persistent socket, with no persistent foreground notification and minimal battery overhead.
- **Relay constraint:** Just like APNs, a publicly published Google Play APK ties `google-services.json` to the publisher's Firebase project, so the service account key cannot be shipped to users' **Steady** instances — public Play Store distribution requires a relay (e.g., `RelayPush`). A personal self-built APK *can* embed the owner's own Firebase project and have **Steady** push to FCM HTTP v1 directly.
- **Dual-transport pattern:** Supporting UnifiedPush (relay-free / self-hosted / F-Droid) alongside FCM (Google Play / relay) lets Android users choose zero-Google self-hosting or zero-setup Play Store reliability.

### 5.3 Framework integration comparison (Android push + actionable buttons + iOS parity)

| Framework | UnifiedPush (Android) | FCM (Android) | Actionable Buttons & Background Handler | iOS APNs & Live Activities |
| :--- | :--- | :--- | :--- | :--- |
| **Native Kotlin** (paired with Swift on iOS) | **First-class.** Official [`UnifiedPush/android-connector`](https://github.com/UnifiedPush/android-connector) Maven library. | **First-class.** Official [`firebase-messaging`](https://firebase.google.com/docs/cloud-messaging/android/client). | **First-class.** Native `NotificationCompat.Action` + `RemoteInput` + `BroadcastReceiver` + `WorkManager` / `CoroutineWorker` for background **Steady** RPC. | N/A (paired with native Swift for first-class APNs, NSE, ActivityKit, Watch). |
| **Flutter** | **First-class.** Official UnifiedPush-maintained [`unifiedpush`](https://pub.dev/packages/unifiedpush) ([repo](https://github.com/UnifiedPush/flutter-connector), [docs](https://unifiedpush.org/developers/flutter/)). | **First-class.** Official [`firebase_messaging`](https://firebase.flutter.dev/docs/messaging/overview/). | **Good.** [`flutter_local_notifications`](https://pub.dev/packages/flutter_local_notifications) supports action buttons, text input, and background isolate callbacks (cold-start Dart isolate adds memory/latency vs. native Kotlin). | Requires Swift platform channel / native Widget Extension target for ActivityKit Live Activities and Swift NSE target for E2E decryption. |
| **React Native / Expo** | **Community / custom native module.** No official upstream UnifiedPush RN package; community wrappers exist ([`expo-unified-push`](https://github.com/juandjara/expo-unified-push), [`react-native-unifiedpush-connector`](https://github.com/balzack/react-native-unifiedpush-connector)), or a thin custom Kotlin module wrapping `android-connector`. | **First-class.** [`@react-native-firebase/messaging`](https://rnfirebase.io/messaging/usage). | **Good.** [`@notifee/react-native`](https://notifee.app/react-native/docs/android/interaction) supports action buttons, quick reply, and headless JS background handlers (or native Kotlin/Swift handlers to avoid JS VM cold-start latency). | Requires native Swift Widget Extension for Live Activities (e.g., via Expo config plugin / native module) and Swift NSE target for E2E decryption. |
| **Tauri v2 Mobile** | **Custom Kotlin plugin required.** No official UnifiedPush plugin. | **Custom Kotlin plugin or third-party crate.** Official [`tauri-plugin-notification`](https://v2.tauri.app/plugin/notification/) (`2.8.1`, `Apache-2.0 OR MIT`, [source](https://github.com/tauri-apps/plugins-workspace/tree/v2/plugins/notification)) is **local-only** (confirms ADR 0013). | **Custom Swift/Kotlin plugin required** for reliable background wake without booting a full `WKWebView` / Android `WebView`. | **Custom Swift plugin + native Xcode targets required** for APNs token registration, NSE, and ActivityKit Widget Extension. |

---

## 6. Verified Facts vs. Unverified / Empirical Items

### Verified from primary sources
- TestFlight, `aps-environment`, APNs `.p8` keys, and App Groups all require paid Apple Developer Program membership ($99/yr); free Personal Teams, AltStore, and SideStore cannot receive real APNs pushes on physical iOS devices and are capped at 7-day signing, 3 active apps, and 10 rolling App IDs/week.
- `xcrun simctl push`, local `UNUserNotificationCenter` actionable notifications (including Watch mirroring), and local `ActivityKit` Live Activities (`pushType: nil`) all work for free.
- Direct HTTP/2 APNs with a `.p8` ES256 JWT (cached & rotated every 20–60 min) supports alerts, actionable buttons, and Live Activities (`apns-push-type: liveactivity`, push-to-start + update tokens, 8h active + 4h Lock Screen, 4 KB payload) with no relay.
- Button taps invoke `UNUserNotificationCenterDelegate.userNotificationCenter(_:didReceive:withCompletionHandler:)` in the main app (not NSE); `UNNotificationServiceExtension` only intercepts `alert` pushes with `mutable-content: 1` and does not run for `liveactivity` pushes.
- Apple Watch mirrors iOS actionable notifications (and routes non-foreground actions back to the paired iPhone) and watchOS 11 Smart Stack Live Activities without any watchOS app target. Tailscale has no watchOS app.
- UnifiedPush speaks RFC 8030 / RFC 8291 Web Push and works without Google or a Stead relay (using e.g. self-hosted `ntfy`); FCM HTTP v1 requires a Firebase project OAuth2 service account key and faces the same public-distribution relay constraint as APNs.
- `apns-h2` (`0.11.0`, `MIT`), `p256` (`0.14.0`, `Apache-2.0 OR MIT`), `jsonwebtoken` (`12.0.0`, `MIT`), `reqwest` (`0.13.5`, `MIT OR Apache-2.0`), `web-push` (`0.11.0`, `Apache-2.0`), and `gcp_auth` (`0.13.1`, `MIT`) all pass Stead's `deny.toml` license allow-list.

### Unverified / requires empirical testing before implementation
1. **Tailscale cold-wake latency inside iOS `didReceive`:** How reliably and quickly an iOS app woken in the background from a Lock Screen or Apple Watch button tap completes a MagicDNS lookup + WireGuard/DERP reconnect + `wss://` Ed25519 challenge-response to **Steady** after the iPhone has been asleep for hours (and whether an HTTPS POST endpoint for background `URLSession` fallback is needed).
2. **Exact background execution deadline & WebSocket survival in `didReceive`:** While ~30 seconds is Apple's typical background callback ceiling, actual wall-clock budget under Low Power Mode and cold app launch (especially if using Flutter's Dart isolate or React Native's JS VM vs. native Swift) should be benchmarked on a physical iPhone.
3. **`apns-h2` (`aws-lc-sys`) cross-compilation on Stead's musl CI targets:** While `aws-lc-sys` passes `deny.toml` licenses, building its C/assembly sources for `aarch64-unknown-linux-musl` in Stead's release workflow has not been tested (pure-Rust `p256` + `rustls` avoids this risk if it proves fragile).
4. **Community React Native UnifiedPush modules:** Whether `expo-unified-push` or `react-native-unifiedpush-connector` handles UnifiedPush v3 / RFC 8291 decryption and killed-app notification rendering reliably on Android 15/16 was not tested on device.
