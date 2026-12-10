# ADR 0016: CLI session, doctor, and export

## Status

Accepted.

## Context

The CLI must work without the user pasting a token, and must not take one on argv. ADR 0015 forbids the CLI from opening `secrets.db` or the keychain. The only bootstrap it has is `POST /v1/tokens` without a bearer on the Unix socket, and calling that for every command would leave a new admin token in the table each time.

`aftersight doctor` has to check the database, the audit chain, the key, and the settings in force. Each of those needs a key or a connection the CLI must not hold.

`aftersight export` writes decrypted frames to disk. That has to show up in the audit log as one event with its range, not only as a series of image reads.

## Decision

At start, the daemon seals one CLI session bearer per scope in `secrets.db`, under `cli.read`, `cli.control`, and `cli.admin`. The token names are `cli-session-read`, `cli-session-control`, and `cli-session-admin`. A stored bearer is kept while its row is active, has the same scope, and its HMAC matches. Otherwise the old row is revoked and a new bearer is issued. This is the same rule as `desktop.admin`. The bearers are handed to the API in memory as `SessionBearers`, which zeroizes them on drop and leaves them out of `Debug`.

`POST /v1/session {"scope": ...}` returns the bearer for that scope. With no `Authorization` header on the Unix socket, the peer uid check at accept is the credential, as for `POST /v1/tokens`. The route answers 403 on TCP, even with an admin bearer. Each call writes a `session.issue` audit row.

The CLI resolves a bearer per command. It uses `AFTERSIGHT_TOKEN` when that is set and well formed. Otherwise it asks for the session of the lowest scope the command needs: `read` for status, search, and export; `control` for pause, resume, and forget; `admin` for tokens and doctor. The bearer lives in process memory for one command.

`GET /v1/doctor` (admin, audited as `doctor`) returns fixed-order checks: `PRAGMA quick_check`, an audit chain verify on the writer task, settings validation, keychain, disk, Screen Recording, Accessibility, and capture state. The keychain, disk, and permission checks come from the health reasons. Each check text is fixed wording plus numbers and field names. The CLI adds local checks that need no secret: the runtime directory and the socket must be owned by the user, with modes 0700 and 0600, and the daemon must answer ping.

When the daemon cannot start, it records why in `<runtime dir>/start-failure.json`: a kind, a time, and for settings, the loader message. The doctor reads that record when nothing answers on the socket. If `capture.db` refuses the key, the daemon probes `secrets.db` without creating it, which tells a replaced keychain item (`key_mismatch`) from a database encrypted under another key or damaged (`database_key`). The daemon's settings check also loads `settings.toml` from disk.

`doctor --repair` offers only chmod of those two paths, start, and restart. Each repair asks for confirmation, and `--yes` skips the prompts. No repair deletes, moves, or rewrites data or the audit log. When stdin is not a terminal and `--yes` was not given, repairs are skipped.

`POST /v1/export {from, to}` (read scope) appends an `export` audit row whose target is `from..to`, and returns its id. The CLI calls it before reading any frame. It then pages the timeline, and writes `frames/<id>.json` and `frames/<id>.jpg` with mode 0600 and `create_new` into a 0700 directory that is new or empty. It writes `manifest.json` last. The CLI prints a warning that the output is unencrypted.

`start`, `stop`, and `restart` call `/bin/launchctl` with fixed arguments against `gui/<uid>/com.aftersight.daemon`, from `~/Library/LaunchAgents/com.aftersight.daemon.plist`. The CLI does not write that plist. The installer owns it.

## Consequences

- Any process running as the user can obtain an admin bearer through the session route. It could already create one through `POST /v1/tokens` (ADR 0015). The session route adds no new principal, and it creates no rows.
- Revoking a session token takes effect on the next daemon start. Until then the API still returns the revoked bearer, and the bearer fails with 401. `aftersight restart` re-issues it.
- Three more active rows appear in `token list`, labelled as sessions.
- Doctor needs the daemon for most checks. When the daemon is down, the CLI reports the local checks and exits 3.
- An interrupted export leaves a directory without `manifest.json`. The audit row is already written.

## Alternatives

- Store a CLI token in a file in the config directory. That is a plaintext bearer on disk, which ADR 0015 rules out.
- Have the CLI read the keychain directly. ADR 0015 rules that out. It would also put key material in a short-lived process.
- Create a new token for each CLI command. The token table would grow without bound, and revocation would be meaningless.
- Run the doctor database checks in the CLI. That needs the database key.
