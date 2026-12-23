# Steady serves an optional web UI, and the serving Steady sends Web Push

The first phone client is a web UI that **Steady** serves, not the Tauri app. Installed as a Home Screen web app, it gets Web Push with no paid Apple developer account, no APNs key and no relay. That's enough for v1 to replace T3's iPhone app. The cost is no notification buttons, no Live Activities and no watchOS app; those wait for a native app later.

- **Serving:** `[web] enabled = false` by default. The files are embedded in the `steady` binary, with a `[web] dir` override for development. They're served from `/` on the same `listen` as the protocol's `/ws`, so the page and the WebSocket share one origin, one proxy route and one certificate. HTTPS comes from `tailscale serve` or Traefik.
- **Stack:** React with shadcn/ui and Tailwind, written so a later Tauri app can reuse the components. It talks to Steady through the TypeScript client ([ADR 0011](0011-our-own-wire-protocol-shared-rust-and-typescript-clients-and-device-key-pairing.md)).
- **Several Environments:** the browser connects directly to every **Environment** it has paired with. Each pairing makes a separate **Device**, all signed with the browser's one key. The browser keeps its own list of Environments, and the **Serving Environment**'s `environments.toml` can suggest entries.
- **Push:** a browser has one push subscription per origin, tied to one VAPID key, so only the Serving Environment's Steady sends that browser's Web Push. Its Steady already holds an event subscription to every Environment with `notify = true`, and applies the browser Device's own per-kind settings. That's the same rule as native notifications: remote Steady instances emit facts, and one Steady decides and delivers. The subscription is stored on the Device and revoked with it.

## Considered Options

- **Tauri first, with native APNs.** This needs a paid account, and a published app needs a relay that we run. Tauri's notification plugin is local-only, and its WKWebView can't receive Web Push. It's deferred to a later phase.
- **One web UI per Environment,** each installed separately. This is simpler for push, but you'd juggle one Home Screen app per machine.
- **The Serving Environment forwarding traffic to the others.** The browser would talk to one Steady only, but that Steady would become a relay and a single point of failure for every Environment.
- **Each owning Steady pushing directly,** as the webhook does. This needs every Steady to share one VAPID private key, which copies a secret between machines.

## Consequences

- iOS requires 18.4 or later: Declarative Web Push opens the Thread or **Needs you** item from the notification's `navigate` URL. Other browsers use a service worker's `notificationclick` handler.
- iOS has no silent push, and its `close()` is unreliable, so a notification isn't withdrawn on iOS when its item is handled. The next push corrects the badge, and a handled item opens marked as answered. Desktop browsers close it from the service worker.
- If the Serving Environment is down, you get no pushes; the ntfy webhook remains the fallback.
- If the browser evicts the key's storage, you pair again; the old Device stays listed with "last seen" until you revoke it. The web UI requests `navigator.storage.persist()` when pairing to make eviction less likely.
- Every Environment the phone uses needs its own `wss://` Route the phone can reach, and an `allowed_origins` entry for the Serving Environment. The Serving Environment itself needs no entry, because its own origin is allowed by default.
- The v1 web UI covers **Needs you**, the **Thread** list and the conversation. Terminals, diffs and Settings stay in `stead`.
