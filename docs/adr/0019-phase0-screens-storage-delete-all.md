# ADR 0019: Phase 0 screens, storage usage, and "Delete all data"

## Status

Accepted. Extends [ADR 0018](0018-desktop-app.md) and [ADR 0010](0010-retention-and-forget.md).

## Context

The desktop app gains its Phase 0 screens: Timeline, Search, a frame viewer, Privacy, and Status. Three of them needed something the daemon did not offer:

1. The Privacy and Status screens show disk usage against the storage cap. No route reported it.
2. Privacy promises "Delete all data". Forgetting every range removes rows and files, but files can survive a crash halfway, and the key that decrypts them would still exist.
3. The timeline draws a whole day, up to 10,000 frames or more, while `/v1/timeline` pages 200 rows at a time under a per-token rate limit of 20 requests per second.

Every screen renders captured text, which third parties wrote (T23).

## Decision

**`GET /v1/storage`** (read). Returns `used_bytes` (regular files under the data folder, without following symlinks), `media_bytes` (the sealed frames), `cap_bytes` (`retention.max_storage_gb` × 10^9), `disk_free_bytes`, and `partial`. `partial` is true when the walk stopped at 2,000,000 entries; `used_bytes` is then a floor. The walk runs on a blocking thread.

**`POST /v1/data/delete-all`** (admin). The body must be exactly `{"confirm": "delete all data"}`; anything else is a 400 and erases nothing. The handler appends the `data.delete_all` audit row first; if the row cannot be written, nothing is erased. Then the daemon's `DataEraser`:

1. holds capture (an open pause), so nothing new is sealed;
2. destroys the master key (`MacKeychainStore::destroy_master`; the test keystore removes its key file). If this fails, the answer is 503 and no file is touched;
3. removes the data folder (database, WAL, sealed frames, `secrets.db`, settings) and the logs folder;
4. answers `{key_destroyed, files_removed, restarting}` and exits 500 ms later, without a graceful shutdown that could flush files back.

The key goes first, so from step 2 on everything captured is unreadable ciphertext even if step 3 stops partway. `files_removed: false` reports that case. launchd's `KeepAlive` starts a fresh daemon, which creates a new key and first-run settings with capture off, so the app returns to onboarding. A daemon started by hand just exits. The audit row is erased with everything else; the erase exists to leave nothing behind.

**Desktop commands.** Ten more commands, each validated in Rust before any daemon call: `get_health`; `timeline_day(from, to)` (at most 26 h); `forget_range(from, to)` (at most 24 h; the viewer sends one minute); `get_storage`; `list_tokens`; `revoke_token(id)`, which refuses the app's own `desktop` token and `cli-session-*` tokens; `get_privacy` and `update_privacy` (exclusions, window-title patterns, scrub level, private browsing, retention days, storage cap, MCP exclusions, with the existing `confirm_weaken` flow); `app_catalog`, which lists running regular apps through `NSWorkspace` and installed bundles from the `Info.plist` files in `/Applications`, `/System/Applications`, and `~/Applications` (bundle id and name only, control characters stripped); and `delete_all_data(confirm)`, which checks the phrase, then drops the in-memory bearer so the next call asks the new daemon for one.

**Day index.** `timeline_day` pages `/v1/timeline` in Rust and returns compact rows (`id`, `ts`, `app`, `title` cut to 160 characters), oldest first, capped at 20,000 with a `truncated` flag that keeps the newest. A 429 is waited out (100 ms, up to 50 times). The webview keeps the last four day indexes and drops them on any forget or erase. The frame viewer's previous and next come from the same index, so they are chronological.

**Rendering.** Captured text is rendered as React text nodes only. Search terms are wrapped in `<mark>` by splitting text into segments, and `[REDACTED:KIND]` markers become chips whose tooltip names the kind; neither builds an HTML string. ESLint's `no-restricted-syntax` rejects `dangerouslySetInnerHTML`, `innerHTML`, `outerHTML`, and `insertAdjacentHTML` as errors, and a test lints a component that uses `dangerouslySetInnerHTML` and expects that error. The scrubber draws app bands on a canvas, one rectangle per run of an app rather than per frame. The filmstrip and the search results are TanStack virtual lists, and thumbnails load only once scrolling stops.

**Browser-mock mode.** `VITE_MOCK=1` (`bun run dev:mock`) replaces the Tauri backend with an in-memory daemon holding about 10,000 fixture frames per day. Component tests use the same mock. `main.tsx` imports it only behind the build-time `import.meta.env.VITE_MOCK === "1"` check, so a normal build drops it. A test pins that import, and CI and `check-release.sh` fail if the mock's marker string appears in `dist/`.

**UI tests.** Vitest with happy-dom runs the component tests; it replaced `bun test` because Vitest's module mocks and fake timers work with Testing Library. Playwright drives a `VITE_MOCK=1` production build in Chromium for flows, XSS, axe-core accessibility in both themes, and frame rate on a 10,000-frame day, and CI runs it. `bun run screenshots` in `apps/desktop` writes a screenshot of each screen to `docs/screenshots/phase0/`; they are generated locally and not committed.

**Theme.** Components use semantic color tokens (`bg-surface`, `text-muted`, and so on) defined for light and dark and chosen by `prefers-color-scheme`. Text pairs meet WCAG AA in both.

## Consequences

- Delete-all cannot be undone, by design, and depends on launchd to restart the daemon. The app polls for 90 seconds and then shows that the service has not restarted.
- Thumbnails are full frame images fetched through `aftersight-frame://`, and every fetch is audited (`frames.image`). A settled filmstrip fetches about ten. A dedicated thumbnail route would cut both the bytes and the audit rows; it is not part of Phase 0.
- A 10,000-frame day takes about 50 timeline pages. At 20 requests per second that is roughly 2.5 seconds the first time, and cached after that.
- "Frames today" on the Status screen counts stored frames from the day index. The other counters are since the daemon started.
