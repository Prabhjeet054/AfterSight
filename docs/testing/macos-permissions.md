# macOS permissions

Manual checklist for Screen Recording and Accessibility. Unit tests cover the state table and the restart guard. The System Settings steps need a daemon that owns capture state and persists frames. `aftersightd` does not do that yet: `main` only links the key-service name.

Run the automated rows with:

```text
cargo nextest run -p aftersight-capture -p aftersight-capture-macos
```

The ignored test `request_screen_recording_is_manual` shows the Screen Recording prompt. Leave it ignored.

## Checklist

1. Fresh install, no Screen Recording grant and no Accessibility grant. Start `aftersightd`. Expected: capture is `Stopped`, and the status names the missing grants. The process does not show a permission dialog.
2. Grant Screen Recording in System Settings → Privacy & Security → Screen Recording. Expected: capture becomes `Running`.
3. Revoke Screen Recording. Expected: within 10 seconds capture is `Faulted(PermissionRevoked)` and no new frame is persisted.
4. Grant Screen Recording again. Expected: capture stays `Faulted(PermissionRevoked)` until an explicit resume, and resume is accepted only after preflight is true.
5. With Screen Recording granted, revoke Accessibility. Expected: capture becomes `Degraded(NoAx)`, frames continue, and their text comes from OCR only.
6. Quit and start `aftersightd` again. Expected: no Screen Recording dialog and no Accessibility prompt. `CGRequestScreenCaptureAccess` stays on the onboarding button.

## Run on 2026-11-29

| Step | Result |
| --- | --- |
| 1. Fresh install starts `Stopped` with reasons | Blocked. Debug `aftersightd` exits 0 in 0.31 s. It does not construct a capture state. |
| 2. Grant Screen Recording → `Running` | Blocked. No supervisor applies permission samples to a running pipeline, and ScreenCaptureKit is not in the daemon. |
| 3. Revoke → `Faulted` within 10 s, no new frames | Blocked for the same reason. The state table refuses `Faulted(PermissionRevoked)` + `Resume` and accepts `resume_with_screen(true)` only. |
| 4. Re-grant stays faulted until resume | Blocked on the machine. The mock-source test covers this edge. |
| 5. Revoke Accessibility → `Degraded(NoAx)`, OCR-only frames | Blocked. No macOS frame path persists OCR frames yet. The effect for a running pipeline is `DegradeAccessibility`. |
| 6. Launch does not prompt | Pass. See below. |

### Launch evidence

Binary: debug `aftersightd` built from this tree.

- `otool -L` links Security, CoreFoundation, libiconv, and libSystem. It does not link CoreGraphics, AppKit, or ApplicationServices.
- `nm -u` has no `CGRequestScreenCaptureAccess`, `CGPreflightScreenCaptureAccess`, `AXIsProcessTrustedWithOptions`, or `NSWorkspace` import.
- Two launches exited 0. The first took 0.31 s of wall time. A system permission dialog would have blocked the process.
- `log show --last 2m` with subsystem `com.apple.TCC` had no AfterSight or prompt lines after those launches.
- `mac::tests::checks_do_not_ask_for_a_prompt` calls preflight and `AXIsProcessTrustedWithOptions` with the prompt forced off. It finished in 0.051 s. `request_screen_recording_is_manual` stayed skipped.

### Automated rows from the same run

| Check | Test | Result |
| --- | --- | --- |
| Every state and transition, including `Faulted(PermissionRevoked)` → `Running` without resume | `every_transition_is_explicit_and_illegal_ones_are_refused` | Pass. 13 states × 14 transitions = 182 pairs. |
| Every grant pair through `ScriptPermissions`, and each effect is a legal edge | `every_permission_sample_uses_the_mock_and_only_legal_edges` | Pass. 13 states × 4 samples. |
| 20 permission changes in 2 s | `twenty_changes_in_two_seconds_restart_once` | Pass. 20 events, 1 restart. |

`cargo nextest run -p aftersight-capture -p aftersight-capture-macos`: 20 passed, 1 skipped.
