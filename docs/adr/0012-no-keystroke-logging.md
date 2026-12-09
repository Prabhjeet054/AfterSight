# ADR 0012: No keystroke logging in Phase 0

## Status

Accepted.

## Context

Idle detection needs to know whether someone is at the machine. A global event tap (`CGEventTap`) would deliver every key and mouse event, including passwords and 2FA codes. That is keystroke logging. It also requires the Input Monitoring permission.

Phase 0 search covers what was on screen: accessibility text and OCR. It does not search the keys that produced that text. A tap would observe secrets the scrubber is built to keep off the capture path, and the only idle question Phase 0 asks is whether the user has been active recently. That question does not need the key values.

[ADR 0010](0010-retention-and-forget.md) is the retention decision and stays as it is. This record is 0012 because 0010 and [ADR 0011](0011-screencapturekit.md) are already accepted.

## Decision

Phase 0 does not install a keyboard or mouse event tap. `MacTriggerSource` does not call `CGEventTapCreate`, does not enable a tap, and does not record key codes.

Activity for the idle tick is `CGEventSourceSecondsSinceLastEventType` with the any-input event type and `kCGEventSourceStateHIDSystemState`. That call returns a duration. It does not deliver events and does not request Input Monitoring.

The idle tick fires only while that duration is under 60 seconds. There is no catch-up burst when the user returns. Lock, machine sleep, and display sleep emit pause and suppress every capture trigger until the last of those holds clears.

Focused-window and title changes come from an `AXObserver` on the frontmost app (`AXFocusedWindowChanged` and `AXTitleChanged`), debounced by 500 ms. The callback records that something changed. It does not read the title or any accessibility value.

## Consequences

Phase 0 cannot list the keys the user pressed. Tab switches still arrive through the accessibility notifications. Idle captures still happen while the user is active. A later phase that wants keystroke features has to write a new ADR. This one does not leave a disabled tap in the binary.
