# Aftersight desktop app

The menu-bar app: first-run onboarding, search, a frame viewer, settings, and control of the `aftersightd` login item. Tauri 2, React 18, TypeScript (strict), Vite, Tailwind, Radix UI primitives, and Zustand, built with bun. macOS 13 or newer.

The design and its security rules are in [ADR 0018](../../docs/adr/0018-desktop-app.md).

## Layout

| Path | What it is |
| --- | --- |
| `src/` | The webview. `lib/ipc.ts` is its only way to the daemon. |
| `src-tauri/src/commands.rs` | The 20 commands the webview may call. |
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
bun run lint && bun run typecheck && bun run test   # frontend
(cd src-tauri && cargo clippy --all-targets -- -D warnings && cargo test)
bun run app:dev                                      # needs a running daemon
```

`app:dev` talks to whatever daemon answers on the usual socket. A development build has no bundled daemon, so start one with `aftersight start` or by running `aftersightd`. The Settings tab then reports the background service as "not_found".

## Build

```bash
bun run app:build
```

This builds `aftersightd` in release mode, copies it to `src-tauri/binaries/aftersightd-<target>`, and runs `tauri build` with `tauri.release.conf.json`, which bundles the daemon as `Contents/MacOS/aftersightd`. Signing and notarization are not set up yet. `SMAppService` needs a signed app for the login item to register outside development.
