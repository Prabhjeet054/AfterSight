# Phase 0 v0.1.0 data directory fixture

A small, synthetic data directory written by the **unchanged Phase 0 code**
(schema version 3, ASM1 version 1, settings schema 1). `tests/upgrade_v0_1_0.rs`
copies it to a temporary directory and upgrades the copy in place. Never open
this directory directly: an open would migrate the committed file.

Nothing here is real user data. It is encrypted with a **test key**:

- Master key: 32 bytes of `0x5A`, loaded with `MasterKey::from_test_bytes`.
- Clock origin `T0` = `1764583200000` (2025-12-01T10:00:00Z). `app_version` = `0.1.0`.

| File | Contents |
|---|---|
| `capture.db` | SQLCipher, migrations 0001–0003, no WAL. Apps TextEdit and Safari; frames 1–3 (text contains `fixturecanary`, frame 2 has one `[REDACTED:APIKEY]`); segments 1 and 2 with wrapped keys; tokens `fixture-read` (scope `read`, hash `0x11`×32) and `fixture-control` (scope `control`, hash `0x22`×32); one chained audit row; one ended capture session. |
| `media/2025/12/01/<segment>/<frame>.asm` | ASM1 version 1. Plaintext is `FIXTURE-IMAGE-<frame id>`. |
| `settings.toml` | Phase 0 default settings, `schema_version = 1`. |

`capture.db` is re-allowed in the root `.gitignore`, which ignores `*.db`.
Do not regenerate this fixture with newer code: its value is that it was
written by v0.1.0.
