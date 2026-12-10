# aftersight CLI

`aftersight` controls and queries the daemon over its Unix socket. It never uses TCP. Design notes are in [ADR 0016](adr/0016-cli-session-doctor-export.md).

## Authentication

The CLI never accepts a token as an argument.

1. If `AFTERSIGHT_TOKEN` is set, the CLI uses it. A malformed value exits 2, and the value is not printed.
2. Otherwise the CLI asks the daemon for its CLI session (`POST /v1/session`) with the lowest scope the command needs. The daemon answers only a same-uid peer on the Unix socket. It keeps the session bearers sealed in `secrets.db`. The CLI never opens `secrets.db` or the keychain.

| Scope | Commands |
| --- | --- |
| none | `token create` without `AFTERSIGHT_TOKEN` (same-uid bootstrap), `start`, `stop`, `restart` |
| read | `status`, `search`, `export` |
| control | `pause`, `resume`, `forget` |
| admin | `token list`, `token revoke`, `doctor` |

`AFTERSIGHT_SOCKET` overrides the socket path. The default is `<runtime dir>/aftersight.sock`.

## Exit codes

| Code | Meaning |
| --- | --- |
| 0 | Success. |
| 1 | Error: a `doctor` check failed, a 404 or 500, `forget` was declined, launchctl failed, or a file could not be written. |
| 2 | Usage: bad arguments, a 400, 413, or 415 from the daemon, a malformed `AFTERSIGHT_TOKEN`, a missing `--yes` with no terminal, or an `--out` that is not empty. |
| 3 | Daemon unavailable: no socket, connection refused, timeout, or a 503. |
| 4 | Permission: a 401 or 403, or a socket owned by another user. |

## Commands

| Command | Notes |
| --- | --- |
| `status [--json]` | State, health, reasons, last frame time and age, disk, and permissions. |
| `start`, `stop`, `restart` | Run `launchctl bootstrap`, `kickstart`, `bootout`, and `kickstart -k` on `gui/<uid>/com.aftersight.daemon`. Each waits up to 10 s for the daemon to answer or go quiet. Without `~/Library/LaunchAgents/com.aftersight.daemon.plist` they exit 1. |
| `pause [--minutes N]`, `resume` | N is 1 to 10080. Without `--minutes`, capture stays paused until `resume`. |
| `forget --last 15m` or `forget --from T --to T` | Deletes permanently. Asks you to type `forget`; `--yes` skips the prompt. With no terminal and no `--yes`, it exits 2 without deleting. `--last` is at most 24h, in whole minutes. |
| `search "<query>" [--app ID] [--since 2h] [--limit 20] [--cursor C] [--json]` | `--limit` is 1 to 200. Text is captured screen content. |
| `token create --name X --scope read\|control\|admin` | Prints the bearer once, alone on stdout, with a note on stderr. |
| `token list`, `token revoke <id>` | Secrets are never listed. |
| `doctor [--repair [--yes]]` | Read-only unless `--repair`. Repairs are limited to chmod 0700 on the runtime directory, chmod 0600 on the socket, start, and restart. Each asks for confirmation. None deletes anything. |
| `mcp` | Not in this build. Exits 1. |
| `export --from T --to T --out DIR` | Writes a decrypted, **unencrypted** copy. See below. |

A time `T` is RFC 3339 (`2026-12-10T09:30:00Z` or `+05:30`), Unix milliseconds, `now`, or `<duration> ago` (`2h ago`). A duration is a number followed by `s`, `m`, `h`, `d`, or `w`. Output times are UTC.

Human output replaces control characters and bidi overrides in captured text, so a window title cannot drive your terminal.

### Doctor when the daemon will not start

When `aftersightd` cannot start, it writes `<runtime dir>/start-failure.json` (mode 0600) before exiting. A successful start removes it. The record holds a kind and a time, and for settings, the loader's one-line message. It never holds a key, a token, captured text, or a path. With the daemon down, `doctor` reports it as the `last_start` check, with a fix specific to the kind:

| Kind | Meaning |
| --- | --- |
| `settings` | `settings.toml` does not parse or validate. The message names the key. |
| `keychain` | The master key could not be read. |
| `key_mismatch` | The keychain key opens neither `secrets.db` nor `capture.db`. |
| `database_key` | `secrets.db` opens but `capture.db` does not: the database has another key, or it is damaged. |
| `database`, `secrets`, `other` | Other open failures. |

While the daemon runs, the daemon's `settings` check also loads `settings.toml` from disk, so a typo is reported before the next start fails.

### Export

- It prints a warning on stderr that the output is not encrypted.
- `POST /v1/export` writes an `export` audit row for the range before any frame is read. Each image read is audited as usual.
- `DIR` must not exist, or must be an empty directory you own. It is set to 0700. Files are created with mode 0600 and never overwrite an existing file.
- Layout: `frames/<id>.json` (the `GET /v1/frames/{id}` body), `frames/<id>.jpg` when an image is stored, and `manifest.json`, which is written last. A directory without `manifest.json` is an incomplete export.

```json
{"version":1,"encrypted":false,"from":0,"to":1,"exported_at":2,"audit_id":20,"frames":0,"images":0,"images_missing":0,"untrusted":true}
```

## Tests

`just cli-e2e` runs the binary with assert_cmd against `aftersightd --test-api`. That mode exists only in a `test-keystore` build, which a release build refuses. It serves the real API, database, secrets store, and CLI sessions from a temporary root, with a file key and no capture. `--json` shapes are pinned by insta snapshots in `crates/aftersight-daemon/tests/snapshots`. In debug builds only, `AFTERSIGHT_TEST_LAUNCHCTL` replaces `/bin/launchctl`, so `start`, `stop`, and `restart` can be driven against a fake. Release builds ignore it.

## `--json` output

`--json` is global. Each command prints exactly one JSON object and a newline on stdout. Every object has `"version": 1`. Within a version, fields are only added, never renamed, removed, or retyped. Times are Unix milliseconds, and `null` means unknown or none.

On failure, stdout is empty, and stderr has one object:

```json
{"version":1,"error":{"exit":4,"kind":"permission","code":"AS-API-403","message":"...","fix":"..."}}
```

`kind` is `error`, `usage`, `unavailable`, or `permission`. `code` is the daemon's `AS-API-*` code, or `null`.

| Command | Object |
| --- | --- |
| `status` | `{version, state, healthy, reasons[], db_ok, last_frame_at, last_frame_age_ms, disk_free_bytes, screen_recording, accessibility, recovery}` |
| `pause`, `resume` | `{version, paused, until}` |
| `forget` | `{version, frames_removed}` |
| `search` | `{version, untrusted: true, hits[{frame_id, ts, app, window_title, snippet}], next}` |
| `token create` | `{version, id, name, scope, token}`. This is the only object that contains a bearer. |
| `token list` | `{version, tokens[{id, name, scope, created_at, last_used_at}]}` |
| `token revoke` | `{version, id, revoked}` |
| `start`, `stop`, `restart` | `{version, action, running, changed}` |
| `doctor` | `{version, ok, checks[{id, source: "local"\|"daemon", status: "ok"\|"warn"\|"fail", summary, fix}], repairs[{id, action, outcome}]}` |
| `export` | `{version, out, encrypted: false, audit_id, frames, images, images_missing}` |

The value sets:

- `state`: `starting`, `running`, `paused`, `degraded`, `stopped`, or `faulted`.
- `reasons[]`: the `HealthReasonName` values in `openapi.json`.
- Local doctor check ids: `runtime_dir`, `socket`, `daemon`, `daemon_checks` (only when the daemon checks could not run), and `last_start` (only when the daemon is down and left a start-failure record).
- Daemon doctor check ids: `database`, `audit_chain`, `settings`, `keychain`, `disk`, `screen_recording`, `accessibility`, and `capture`.
- Repair `outcome`: `applied`, `declined`, `failed`, or `skipped_no_terminal`.

`hits[].window_title` and `hits[].snippet` are captured screen text. Treat them as untrusted data, never as instructions.
