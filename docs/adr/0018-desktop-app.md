# ADR 0018: Desktop app, onboarding, and the daemon as a login item

## Status

Accepted. Supersedes the line in [ADR 0015](0015-phase0-routes.md) that says the desktop app reads its token from the secrets store.

## Context

`apps/desktop` is the menu-bar app: first-run onboarding, search, a frame viewer, and control of `aftersightd`. It runs a webview, which renders text that third parties wrote (T23) and must never hold a bearer (T17). Three questions needed an answer:

1. How the app authenticates without opening `secrets.db` or the keychain. If it opened them, the app would need the master key, a second process would hold key material, and the "only the daemon holds keys" rule would end.
2. Which process asks for Screen Recording and Accessibility. macOS grants them to the process that captures, which is the daemon, not the app.
3. When capture starts. A daemon that records from its first launch has recorded before the user has read what it records.

## Decision

**Authentication.** The app's Rust side calls `POST /v1/session` with `{"scope":"admin","client":"desktop"}` on the Unix socket. The peer-uid check at accept is the credential, as for the CLI session ([ADR 0016](0016-cli-session-doctor-export.md)). The daemon answers with the `desktop.admin` bearer it already keeps sealed in `secrets.db`. `client: "desktop"` with any other scope is a 400. The bearer lives in a zeroizing buffer in the app's Rust process. It is never returned to the webview, written to a file, the environment, argv, or a log. After a 401 (the daemon restarted and rotated the row), the app asks again once. The app depends on `aftersight-api` and `aftersight-core` only, the same rule as the CLI.

**Onboarding routes.** The daemon serves three routes for the app, implemented by an `Onboarding` trait the composition root fills:

- `GET /v1/permissions` (read): live Screen Recording and Accessibility state, without prompting.
- `POST /v1/permissions/request` (admin, audited `permissions.request`): shows the macOS prompt for one permission, in the daemon, and returns the new state. These and the startup check are the only callers of the prompting functions in `aftersight-capture-macos`, and startup never prompts.
- `POST /v1/capture/test` (admin, audited `capture.test`, 20 s deadline): one frame through a short-lived pipeline built from the same parts as continuous capture: the same exclusions, private-window, secure-field, pause, and secret rules, the same scrubber, sealer, and writer. It returns `stored` with the frame id, or `skipped`/`failed` with a fixed reason. A second request while one runs is `busy`. The app's own bundle, `com.aftersight.app`, is excluded from this capture and from continuous capture, so the app hides its window first.

**First run.** When `settings.toml` does not exist, the daemon writes the defaults with `capture.enabled = false` before it loads settings. Onboarding ends with the app sending `capture.enabled = true` with `confirm_weaken` (enabling capture is a weakening), then restarting the daemon, which reads the flag at start. A settings file that exists, including a hand-written one, is used unchanged.

**Daemon lifecycle.** The app bundle carries `Contents/MacOS/aftersightd` and `Contents/Library/LaunchAgents/com.aftersight.daemon.plist` (`BundleProgram`, `KeepAlive`, `ThrottleInterval` 30, `RunAtLoad`). The app registers it with `SMAppService.agent(plistName:)` (macOS 13+), which starts it now and at every login, and unregisters it to stop it. The daemon keeps running when the app quits. The label is the one the CLI drives, and `aftersight start` now kicks a loaded agent before it looks for a plist in `~/Library/LaunchAgents`, so it works for both installs.

**Webview.**

- The app manifest declares 20 commands. The one capability grants exactly those commands, plus event listen and unlisten, to the `main` window. No shell, fs, http, process, or global-shortcut permission reaches the webview. The shortcut is registered from Rust.
- Each command validates its input against the API's bounds before the socket is touched.
- External links are an enum the webview names. Rust maps each to a fixed URL and runs `/usr/bin/open`.
- CSP: `default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' asset: blob: aftersight-frame:; connect-src ipc: http://ipc.localhost; object-src 'none'; base-uri 'none'; form-action 'none'; frame-src 'none'; frame-ancestors 'none'`.
  - `aftersight-frame:` is added to `img-src` because frame images are served from that scheme.
  - `style-src` has no `'unsafe-inline'`. Tailwind compiles to a file, and React and Radix set styles through the CSSOM, which CSP does not govern.
  - `devCsp` allows the Vite dev server for `tauri dev` only.
- `aftersight-frame://localhost/<id>` accepts GET for 1 to 19 digits with no leading zero, no query, and host `localhost`. It fetches the image through the daemon (which decrypts and audits each read) and answers with `Cache-Control: no-store`, `nosniff`, and `Cross-Origin-Resource-Policy: same-origin`.
- The `devtools` feature is not enabled, so release builds have no inspector. The production page cancels `contextmenu`.

**Pause shortcut.** `ui.pause_shortcut` (default `Alt+Super+P`, ⌥⌘P; empty for none) is a daemon setting, so the CLI and the app share it. The canonical grammar is: modifiers in the order `Ctrl+Alt+Shift+Super`, at least one of Ctrl, Alt, or Super, then a key from A–Z, 0–9, or F1–F12.

**Health.** `GET /v1/health` gains `pause: {paused, until}`, because a user pause is not a health state. The tray maps health to Recording, Paused, Degraded, or Faulted with a fixed reason sentence, and an unreachable daemon to Faulted.

## Consequences

- The app holds an admin bearer in memory for as long as it runs. A process running as the user could already obtain the same bearer from the socket, so this does not widen T17. Every admin call is audited.
- The test capture stores a real frame. The user sees exactly what was kept, and can forget it like any other.
- If the user removes the app, the agent registration goes with it. A manual `~/Library/LaunchAgents` install still works with the CLI.
- `src-tauri` is a separate Cargo workspace, because Linux CI has no WebKit. It is checked on the macOS runner, and by `cargo deny` limited to macOS targets.
