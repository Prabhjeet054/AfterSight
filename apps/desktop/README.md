# Aftersight desktop app

The menu-bar app: first-run onboarding, a timeline, search, a frame viewer, privacy and status screens, settings, and control of the `aftersightd` login item. Tauri 2, React 18, TypeScript (strict), Vite, Tailwind, Radix UI primitives, and Zustand, built with bun. macOS 13 or newer.

The design and its security rules are in [ADR 0018](../../docs/adr/0018-desktop-app.md) and [ADR 0019](../../docs/adr/0019-phase0-screens-storage-delete-all.md).

## Layout

| Path | What it is |
| --- | --- |
| `src/` | The webview. `lib/ipc.ts` is its only way to the daemon. |
| `src/components/` | Screens: Timeline, Search, FrameViewer, Privacy, Status, Settings, the ⌘K palette, onboarding. |
| `src/mock/` | The browser-mock daemon and fixtures (`VITE_MOCK=1`); never in a normal build. |
| `src-tauri/src/commands.rs` | The 30 commands the webview may call. |
| `src-tauri/src/apps.rs` | Running and installed apps for the exclusion pickers. |
| `src-tauri/src/validate.rs` | Input checks for every command. |
| `src-tauri/src/daemon.rs` | The Unix-socket client and the in-memory desktop bearer. |
| `src-tauri/src/frames.rs` | The `aftersight-frame://localhost/<id>` image protocol. |
| `src-tauri/src/tray.rs` | Menu-bar icon, states, and menu. |
| `src-tauri/src/service.rs` | `SMAppService` registration of the daemon (the only `unsafe`). |
| `src-tauri/src/shortcut.rs` | The global pause shortcut. |
| `src-tauri/src/links.rs` | The fixed set of external links. |
| `src-tauri/capabilities/main.json` | The one capability: our commands, plus event listen and unlisten. |
| `src-tauri/launchd/com.aftersight.daemon.plist` | The LaunchAgent copied into `Contents/Library/LaunchAgents`. |

`src-tauri` is its own Cargo workspace. The root workspace excludes it, so Linux CI does not need WebKit.

## Develop

```bash
bun install
bun run lint && bun run typecheck && bun run test   # frontend: ESLint, tsc, Vitest
bun run e2e                                          # Playwright against the mock build
bun run screenshots                                  # docs/screenshots/phase0/*.png
(cd src-tauri && cargo clippy --all-targets -- -D warnings && cargo test)
bun run app:dev                                      # needs a running daemon
bun run dev:mock                                     # the UI in a browser on fixture data
```

`dev:mock` serves the UI at http://localhost:1420 against an in-memory daemon with about 10,000 frames a day, no Tauri and no daemon needed. Deep links help: `?view=search&q=plan`, `?view=privacy`, `?frame=997` (a frame with hostile text), `?palette`, `?onboarding`. Light and dark follow the system setting.

## Tests

- **Vitest** (`bun run test`, `src/**/*.test.ts(x)`, happy-dom): the IPC wrapper, formatting, highlighting and redaction chips, the timeline maths, the mock daemon, the screens, the search debounce and filters, and settings-form validation. `src/test-setup.ts` gives scroll containers a size so the virtual lists render rows in happy-dom.
- **Playwright** (`bun run e2e`, `e2e/*.spec.ts`): builds the app with `VITE_MOCK=1` into `dist-mock/`, serves it with `vite preview` on port 4174, and drives it in Chromium. Every test fails if a JavaScript dialog opens or a page error is thrown. The specs cover the search flow, frame-viewer navigation, forget and delete-all confirmations, XSS payloads in frame text, title, and URL, an axe-core scan of every screen and dialog in light and dark (no serious or critical violations), and frame rate while scrolling and scrubbing a 10,000-frame day (over 50 fps). The frame-rate project runs alone, after the others. Locally, `PLAYWRIGHT_CHANNEL=chrome bun run e2e` uses an installed Chrome; otherwise run `bunx playwright install chromium` once.
- **Screenshots** (`bun run screenshots`): each screen in light and dark at a fixed clock, written to `docs/screenshots/phase0/` (and `screenshots:phase1` to `docs/screenshots/phase1/`). The folder is git-ignored: generate them locally.

`app:dev` talks to whatever daemon answers on the usual socket. A development build has no bundled daemon, so start one with `aftersight start` or by running `aftersightd`. The Settings tab then reports the background service as "not_found".

## Build

```bash
bun run app:build
```

This builds `aftersightd` in release mode, copies it to `src-tauri/binaries/aftersightd-<target>`, and runs `tauri build` with `tauri.release.conf.json`, which bundles the daemon as `Contents/MacOS/aftersightd`. Signing and notarization are not set up yet. `SMAppService` needs a signed app for the login item to register outside development.
