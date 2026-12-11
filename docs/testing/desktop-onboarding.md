# Desktop app: onboarding and shell

Manual checklist for the desktop app on macOS, plus the automated checks that cover the same ground. The design is in [ADR 0018](../adr/0018-desktop-app.md).

## Automated checks

| Area | Where | Run with |
| --- | --- | --- |
| Capabilities, CSP, config | `apps/desktop/src-tauri/src/lib.rs` tests | `cd apps/desktop/src-tauri && cargo test` |
| Command input validation through real IPC (mock runtime, real capability) | `apps/desktop/src-tauri/tests/ipc.rs` | same |
| Commands refused from another window or a remote origin; plugin commands refused | `tests/ipc.rs` | same |
| No command response carries a bearer (against a live test daemon) | `tests/ipc.rs::no_command_response_carries_a_bearer` | `AFTERSIGHT_TEST_DAEMON=$PWD/target/debug/aftersightd cargo test` after `cargo build -p aftersight-daemon --features test-keystore` |
| `aftersight-frame://` refuses traversal, non-numeric ids, ports, userinfo | `src-tauri/src/frames.rs` tests | `cargo test` |
| Release binary has no devtools code; `dist/` has no token, web storage, or remote host | `apps/desktop/scripts/check-release.sh` | `bunx tauri build --bundles app && bash scripts/check-release.sh` |
| Frontend: no HTML sinks, no web storage, no remote URLs; captured text renders inert | `apps/desktop/src/**/*.test.ts(x)` | `bun run test` |
| Phase 0 screens against the mock daemon: frame viewer renders hostile text inert, prev/next, forget a minute, 250 ms search debounce and Enter, ⌘K, delete-all double confirmation, weaken confirmation, protected tokens, 10k-frame timeline slider | `apps/desktop/src/components/screens.test.tsx` | `bun run test` |
| Search debounce (exactly 250 ms, no duplicate request), app and date filters, bad-range and oversized-query refusal, keyboard selection | `apps/desktop/src/components/search.test.tsx` | `bun run test` |
| Redaction chips: label, tooltip, unknown kinds, highlighting leaves HTML as text | `apps/desktop/src/components/redaction-chips.test.tsx` | `bun run test` |
| Settings forms: retention bounds block Save and Enter, weaken confirmation, title-pattern and bundle-id validation, shortcut needs a modifier | `apps/desktop/src/components/settings-forms.test.tsx` | `bun run test` |
| Browser flows against the mock build: search, frame-viewer navigation and focus return, forget needs confirmation, delete-all needs two confirmations and the exact phrase | `apps/desktop/e2e/flows.spec.ts` | `bun run e2e` |
| XSS: `<img src=x onerror=alert(1)>`, `<script>`, and `javascript:` URLs in frame text, title, and URL render as text; a dialog listener and an `alert` canary see nothing | `apps/desktop/e2e/xss.spec.ts` | `bun run e2e` |
| axe-core on 11 screens and dialogs, light and dark: no serious or critical violations | `apps/desktop/e2e/a11y.spec.ts` | `bun run e2e` |
| 10,000-frame day: filmstrip scroll, keyboard scrub, and mouse drag above 50 fps | `apps/desktop/e2e/timeline.spec.ts` | `bun run e2e` |
| `react/no-danger`, `react/no-danger-with-children`, `react/jsx-no-script-url` are errors and fire | `apps/desktop/src/security.test.ts` | `bun run test` |
| Bands, nearest frame, and app counts for 10,000 frames stay under 50 ms | `apps/desktop/src/lib/timeline.test.ts` | `bun run test` |
| New commands refuse bad input before the daemon (day window, forget range, token id, phrase, privacy values) | `tests/ipc.rs::new_screen_commands_validate_before_the_daemon` | `cd apps/desktop/src-tauri && cargo test` |
| Storage and delete-all routes (phrase, scopes) | `crates/aftersight-api/tests/contract.rs` | `cargo test -p aftersight-api --test contract` |
| Delete-all destroys the key, removes the folders, exits, restarts fresh | `cli_e2e.rs::delete_all_data_destroys_the_key_removes_everything_and_exits` | `cargo test -p aftersight-daemon --features test-keystore --test cli_e2e` |
| The desktop path end to end (session, permissions, test capture, pause, exclusion) | `crates/aftersight-daemon/tests/cli_e2e.rs::the_desktop_app_onboards_through_its_session_without_a_stored_token` | `cargo test -p aftersight-daemon --features test-keystore --test cli_e2e` |

## Manual checklist

Use a signed build (`bun run app:build`, then sign). `SMAppService` does not register an unsigned app outside development. Use a fresh macOS user account, so there are no earlier grants, settings, or login items.

1. **First launch.** Open Aftersight.app. Expected: onboarding at step 1. `~/Library/Application Support/Aftersight` does not exist yet, and no permission prompt appears.
2. **Service.** Click Start the service. Expected: either it starts, or macOS asks for approval in Login Items, the app's button opens that pane, and after you allow it the step advances. `launchctl print gui/$(id -u)/com.aftersight.daemon` shows the job. `settings.toml` exists with `enabled = false` under `[capture]`.
3. **Nothing recorded yet.** Run `aftersight status --json`. Expected: state `stopped`, no frames.
4. **Privacy step.** The two lists match docs/PRIVACY.md "What is captured" and "What is never captured". Read the full privacy page opens GitHub in the default browser, not inside the app.
5. **Exclusions.** The default password managers and System Settings are ticked. Untick one and save. Expected: a confirmation dialog names the app; Keep them excluded leaves the setting unchanged. Add `com.apple.Notes` and save. Expected: no confirmation.
6. **Screen Recording.** The "Why" text shows before any prompt. Click Allow. Expected: the macOS prompt names aftersightd, not the app. Grant it in System Settings. Expected: within a few seconds the step shows "Allowed. Verified with the background service." If it does not, Restart the service, then check again.
7. **Accessibility.** As step 6. Also try Continue without it on a second account. Expected: the step advances, and later frames use OCR.
8. **Test capture.** With TextEdit in front and some text plus a fake key such as `sk-test_4eC39HqLyjWDarjtT1zdp7dc`, click Capture once. Expected: the window hides for about a second, then shows the TextEdit image and its text with the key replaced by a `[REDACTED:…]` marker. Repeat with 1Password in front. Expected: "on your exclusion list", no image.
9. **Recording.** Click Start recording. Expected: the tray icon becomes the Recording dot; `aftersight status` says running. Use a few apps for a minute; Search finds their text.
10. **Tray reflects pause.** Choose Pause 15 min in the tray. Expected: the Paused icon, "Paused: Paused by you", and Resume enabled. Press ⌥⌘P. Expected: it toggles back to Recording. Change the shortcut in Settings, then press the old one (nothing happens) and the new one (it toggles).
11. **Revoke → Faulted.** Turn off aftersightd under Screen Recording. Expected: within about 10 s the tray shows Faulted with "Screen Recording permission was removed", and no new frames appear. Re-grant: it stays Faulted until resumed.
12. **Forget.** Tray → Forget last 15 min…. Expected: the window opens at a confirmation; Cancel deletes nothing; Forget reports the count, and those frames no longer show in Search.
13. **Quit keeps recording.** Tray → Quit. Expected: the app and tray icon go away. `aftersight status` still says running, and new frames appear while you work.
14. **Close keeps the app.** Close the window with ⌘W. Expected: the tray stays; Open brings the window back.
15. **Login.** Log out and in. Expected: the daemon is running before you open the app (`aftersight status`), and recording continues.
16. **Stop.** Settings → Stop recording service. Expected: `aftersight status` exits 3 (daemon unavailable), and after logout/login it is still stopped.
17. **No devtools.** In the release build, right-click anywhere (no menu), press ⌥⌘I (nothing), and check that Safari → Develop lists no Aftersight inspectable.
18. **No token in the webview.** In a debug build (`bun run app:dev`), right-click → Inspect. In the console run `Object.keys(localStorage)`, `Object.keys(sessionStorage)`, `document.cookie`, and `indexedDB.databases()`. Expected: all empty. Search the Sources panel for `as_admin_`: no match. Then look in `~/Library/WebKit/com.aftersight.app` and `~/Library/Caches/com.aftersight.app`: `grep -r as_admin_` finds nothing.

## Run on 2026-12-10

Machine: macOS 27.2 (Apple silicon), the development account. No fresh account and no signed build were available, so rows that need `SMAppService` registration, TCC prompts, a real tray, or login cycles were not run.

| Step | Result |
| --- | --- |
| Automated: capabilities, CSP, release config | Pass. Every file in `capabilities/` is checked; only `main.json` exists; no shell, fs, http, process, dialog, or opener permission; no remote origin; no `unsafe-eval` or remote host in the CSP. |
| Automated: command validation through IPC | Pass. Frame ids 0, −1, `i64::MIN` give `invalid_input`; strings, floats, and out-of-range numbers are refused while the arguments are decoded. Oversized query, cursor, app filter, bundle id, exclusion list, and shortcut give `invalid_input`; so do negative and reversed ranges, and limits 0 and 201. A valid id reaches the daemon (`daemon_unavailable` with none running). Two mutation checks were run: dropping `allow-get-status` from the capability failed the ACL test, and skipping the frame-id check failed the validation test. |
| Automated: protocol | Pass. `aftersight-frame://../../etc/passwd`, `localhost/../../etc/passwd`, encoded `..`, `abc`, `12a`, `0x10`, `1e3`, `%31%32`, a port, and `user@localhost` are refused. The `user@` case was accepted before this run and is now fixed: the handler compares the whole authority. A fragment does not change the id. |
| Automated: no bearer in command responses | Pass, against the seeded test daemon: 13 commands, including the test capture. |
| 4. Release has no devtools | Pass. `scripts/check-release.sh` on a `tauri build` release binary: no `developerExtrasEnabled` and no `setInspectable:`. The control string `drawsBackground` is present, so stripping does not explain the result. The debug binary contains both strings and fails the script, as expected. Not checked by hand (step 17). |
| 6. No token in `dist/` | Pass. No bearer pattern, `Authorization`, `desktop.admin`, web-storage API, or remote host. Two inert URLs are allowed: React's error-decoder text and Tailwind's license comment. Runtime storage in a debug webview (step 18) not run. |
| Manual steps 1–18 | Not run: they need a fresh account, a signed build, and an operator. |
