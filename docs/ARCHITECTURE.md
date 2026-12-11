# Architecture

Phase 0 is a single-user macOS daemon, `aftersightd`, with a CLI, an MCP server, and a Tauri app. Captured frames and text are more sensitive than a password manager. This document is the contract for every later prompt. Code that disagrees with it is a bug.

Related documents: [threat model](THREAT_MODEL.md), [privacy](PRIVACY.md), [performance budget](PERF_BUDGET.md), [security policy](SECURITY.md), [license](adr/0001-license.md).

## Pipeline

```
┌──────────────────────────── aftersightd (daemon) ────────────────────────────┐
│                                                                              │
│  Triggers (NSWorkspace app/window switch, idle tick, manual)                 │
│        │                                                                     │
│        ▼                                                                     │
│  PrivacyGate ── paused? locked? excluded app? private window? DRM? disk OK?  │
│        │ pass                                                                │
│        ▼                                                                     │
│  CaptureBackend (ScreenCaptureKit, timeout) ──► FrameDiff (dHash, skip same) │
│        │ changed                                                             │
│        ▼                                                                     │
│  TextSource: AX tree (pw fields excluded) ──► if empty: OCR worker (Vision)  │
│        │                                                                     │
│        ▼                                                                     │
│  Scrubber (regex + Luhn + entropy + key-block) ──► redaction spans           │
│        │                                                                     │
│        ▼                                                                     │
│  MediaWriter: JPEG ─► XChaCha20-Poly1305 ─► atomic write (0600)              │
│        │                                                                     │
│        ▼                                                                     │
│  DbWriter actor (single writer) ──► SQLCipher: frames, frame_text, FTS5      │
│                                                                              │
│  Supervisor: liveness by progress, watchdog, disk pressure, fail-closed      │
│  Retention: segment keys, crypto-shred, forget-last-N                        │
│                                                                              │
│  API (axum): UDS 0600 (default) + optional 127.0.0.1 TCP                     │
│    auth (scoped bearer) · Host check · limits · audit log · OpenAPI          │
└───────────────┬──────────────────────┬──────────────────────┬────────────────┘
                ▼                      ▼                      ▼
         aftersight CLI         aftersight mcp (stdio)   Tauri desktop app
                                 (untrusted-data framing)  (onboarding, timeline,
                                                           search, pause, forget)
```

Capture is the hot path. The OS callback never blocks on OCR, the database, disk, or the network. Stages connect with bounded channels. When a processing channel is full, the oldest pending processing work is dropped and a metric is incremented. The compare loop does not allocate per frame. See [ADR 0004](adr/0004-single-db-writer.md), [ADR 0005](adr/0005-a11y-first-ocr-fallback.md), and [ADR 0006](adr/0006-scrub-before-persist.md).

Health is the timestamp of the last frame that was persisted, not a live thread. On permission loss, a full disk, a missing key, or a database fault, capture stops and stays stopped until recovery is explicit.

## Key hierarchy

```
Master Key (256-bit, random)  ── stored in macOS Keychain (kSecAttrAccessibleWhenUnlockedThisDeviceOnly)
   │  HKDF-SHA256(info = "aftersight/v1/<class>")
   ├── db_key           → SQLCipher PRAGMA key (raw key form)
   ├── media_root_key   → HKDF(info="media/<segment_id>") → per-segment media key  (crypto-shredding)
   ├── secrets_key      → encrypted credential store
   ├── token_hmac_key   → hashing API tokens
   └── audit_key        → HMAC chain over audit log entries (tamper evidence)
```

The master key is 32 bytes from the OS RNG. It is stored as a generic password, service `com.aftersight.master`, with accessibility `kSecAttrAccessibleWhenUnlockedThisDeviceOnly`, and it is not iCloud-synchronizable. Callers outside `aftersight-crypto` never see raw key bytes; they use a `with_key` closure. Key types have no `Debug` and no `Serialize`.

Prompt 07 stores a wrapped per-segment media key (random key encrypted under `media_root_key`) so a segment can be crypto-shredded by deleting the wrapped key. Derivation info is `aftersight/v1/<class>/<context>`. A non-secret key-check value, `HMAC(master, "aftersight-kcv")`, distinguishes a wrong key from a corrupt file. Startup then fails closed and does not create a fresh database over an existing file.

Encryption is always on. See [ADR 0002](adr/0002-encryption-at-rest.md).

## Data model

Phase 0 SQLite tables, inside the SQLCipher capture database:

| Table | Purpose |
|---|---|
| `schema_meta` | schema version, created_at, app version |
| `capture_sessions` | daemon run id, started/stopped, stop reason |
| `segments` | 1-hour retention buckets; `key_id`, `shredded_at` |
| `apps` | bundle id, display name (deduped) |
| `frames` | id, ts, segment_id, monitor_id, app_id, window_title (scrubbed), url (scrubbed), media_path, phash, text_source (`ax`/`ocr`/`none`), redaction_count |
| `frame_text` | frame_id, text (scrubbed), char_len |
| `frame_text_fts` | FTS5 external-content index over `frame_text.text` + window title + app |
| `api_tokens` | id, name, scope, hmac_hash, created_at, last_used_at, revoked_at |
| `audit_log` | ts, actor_token_id, action, target, result, prev_hmac, hmac |
| `forget_requests` | from_ts, to_ts, requested_at, completed_at |

Indexes: `frames(ts)`, `frames(app_id, ts)`, `frames(segment_id)`.

`frame_text_fts` uses tokenizer `unicode61 remove_diacritics 2` and `prefix='2 3'`. It is updated inside the same write transaction as the frame insert, not by triggers. Prompt 14 adds `segments.wrapped_key` for the wrapped per-segment media key. The credential store is a separate SQLCipher file, `secrets.db`, owned by `aftersight-secrets`, not this schema.

Timestamps are UTC milliseconds (`i64`). Identifiers are opaque newtypes (`FrameId`, `SegmentId`, `SessionId`, `AppId`, `TokenId`).

## Dependency direction

Ranks increase toward the composition root. A workspace crate may depend on a crate of strictly lower rank. An edge to the same rank or a higher rank is forbidden.

| Rank | Crate |
| --- | --- |
| 0 | `aftersight-core` |
| 1 | `aftersight-config` |
| 2 | `aftersight-fs` |
| 3 | `aftersight-crypto` |
| 4 | `aftersight-secrets` and `aftersight-scrub` (siblings) |
| 5 | `aftersight-models` (Phase 1) |
| 6 | `aftersight-db` |
| 7 | `aftersight-governor` (Phase 1) |
| 8 | `aftersight-capture`, `aftersight-audio`, and `aftersight-embed` (siblings; audio and embed are Phase 1) |
| 9 | `aftersight-capture-macos` and `aftersight-audio-macos` (siblings; audio-macos is Phase 1) |
| 10 | `aftersight-llm` (Phase 1) |
| 11 | `aftersight-api` |
| 12 | `aftersight-daemon` |

Written with the arrow pointing at the dependency:

```
core <- config <- fs <- crypto <- secrets/scrub <- models <- db <- governor
  <- capture/audio/embed <- capture-macos/audio-macos <- llm <- api <- daemon
```

`aftersight-cli` is not on this stack. It depends only on API client types (the client module of `aftersight-api`) and on `aftersight-core` for ids, clocks, and error codes. It does not depend on the daemon, the database, capture, audio, models, crypto, or the secrets store. The desktop app's `src-tauri` crate follows the same rule.

Extra edges the rank rule would allow and this document still forbids:

- `aftersight-api` does not depend on `aftersight-capture-macos` or `aftersight-audio-macos`. The daemon is the only composition root that names a macOS backend.
- `aftersight-llm` does not depend on `aftersight-audio`, `aftersight-capture`, or their macOS backends. It may depend on `aftersight-db` (read-only types) and `aftersight-embed`: the model runtime reads stored, scrubbed text, never live capture.
- `aftersight-db` does not depend on `aftersight-secrets`. The capture database and the credential database stay apart.
- `aftersight-api` depends on `aftersight-scrub` only for the second scrub pass on MCP output.
- `aftersight-core` does not depend on `aftersight-scrub`. Core defines a `Redactor` trait; scrub implements it.
- Siblings at one rank do not depend on each other (`secrets`/`scrub`, `capture`/`audio`/`embed`, `capture-macos`/`audio-macos`).

`scripts/check_deps.py` enforces all of this from `cargo metadata` for the root workspace and `apps/desktop/src-tauri`: an edge to the same or a higher rank, a banned edge, a client depending on anything outside `{aftersight-core, aftersight-api}`, or a workspace crate with no rank fails CI. Its unit tests are `scripts/test_check_deps.py`. A new crate is added to the table here and to `RANKS` in the script in the same change.

Dev-dependencies follow the same direction. `proptest` is a dev-dependency only.

## Crates

### aftersight-core

Shared types, errors, identifiers, time, and redacting tracing. No capture, storage, or network knowledge.

Public API sketch:

```rust
struct FrameId(/* newtype */); // same pattern for SegmentId, SessionId, AppId, TokenId
trait Clock { fn now_ms(&self) -> i64; }
struct SystemClock;
struct TestClock; // advanced only by tests

struct Sensitive<T>; // Debug and Display print "[REDACTED]"
enum CoreError { Config, Io, Crypto, Db, Permission, Capture, Api, Integrity }
// each variant carries a stable code ("AS-CRYPTO-001") and a user-safe message

trait Redactor: Send + Sync { fn scrub_log_field(&self, value: &str) -> String; }
fn init_tracing(cfg: TracingConfig);
struct Metrics; // atomic counters; fn snapshot(&self) -> MetricsSnapshot
struct HealthReport; // state, reasons, last_frame_persisted_at, metrics, disk, db, permissions
```

Dependencies allowed: none in the workspace.

Dependencies forbidden: every other Aftersight crate.

### aftersight-config

Typed settings, validation, and secure defaults. Unknown keys are errors. There is no setting that disables API authentication or encryption.

Public API sketch:

```rust
struct Settings { schema_version, capture, privacy, retention, api, ui }
impl Settings {
    fn validate(&self) -> Vec<Violation>; // all violations, not the first
    fn load(paths: &AppPaths, env: &Env, cli: &Overrides) -> Result<Settings, CoreError>;
    fn to_toml(&self) -> String;
}
```

Load order is defaults, then the file, then `AFTERSIGHT_*` for non-security keys, then CLI overrides. Environment and CLI overrides can only make privacy settings stricter. Removing a default exclusion is a file or audited API edit, not an env var.

Dependencies allowed: `aftersight-core`.

Dependencies forbidden: `aftersight-fs` and everything above it. Atomic save is `aftersight-fs::atomic_write` called by the daemon with bytes this crate produced.

### aftersight-fs

Secure paths, permissions, and atomic writes.

Public API sketch:

```rust
struct AppPaths { data_dir, config_dir, logs_dir, media_dir, runtime_dir }
fn ensure_private_dir(path: &Path) -> Result<(), CoreError>;       // 0700
fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), CoreError>; // 0600, fsync, rename
fn secure_open_read(path: &Path) -> Result<File, CoreError>;       // refuse symlink, wrong uid
fn disk_free_bytes(path: &Path) -> Result<u64, CoreError>;
fn cleanup_stale_tmp(dir: &Path, older_than: Duration) -> Result<(), CoreError>;
```

`data_dir` resolves to `~/Library/Application Support/Aftersight`. `logs_dir` is `~/Library/Logs/Aftersight`. The Unix socket directory is `data_dir/run`, not `/tmp`. A data directory under `~/Documents` or `~/Desktop` is refused. `data_dir` and `media_dir` get the Time Machine exclusion xattr.

Dependencies allowed: `aftersight-core`, `aftersight-config`.

Dependencies forbidden: `aftersight-crypto` and everything above it.

### aftersight-crypto

Key hierarchy, Keychain access, and the ASM1 AEAD file format. This crate may contain `unsafe` only with a `// SAFETY:` comment and a test.

Public API sketch:

```rust
struct MasterKey; // no Debug, no Serialize; zeroized on drop
trait KeyStore {
    fn load_or_create_master(&self) -> Result<MasterKey, CoreError>;
    fn rotate_master(&self) -> Result<(), CoreError>;
    fn destroy_master(&self) -> Result<(), CoreError>;
}
enum KeyClass { Db, MediaRoot, MediaSegment(SegmentId), Secrets, TokenHmac, Audit }
fn derive(master: &MasterKey, class: KeyClass, context: &[u8]) -> Zeroizing<[u8; 32]>;
fn with_key<T>(key: &MasterKey, f: impl FnOnce(&[u8; 32]) -> T) -> T;

fn encrypt_to_file(key, frame_id, plaintext, dest) -> Result<(), CoreError>;
fn decrypt_stream(key, frame_id, src) -> Result<impl Read, CoreError>;
```

`MacKeychainStore` is the production store. `InMemoryStore` exists only behind `test` or the `test-keystore` feature. The release daemon fails to compile if that feature is on.

ASM1 layout: magic `ASM1`, version, segment id, XChaCha nonce base, chunk size, then 64 KiB STREAM chunks. AAD for every chunk is the header plus `frame_id`. Chunk size above 1 MiB is rejected. Parsing never panics.

Dependencies allowed: `aftersight-core`, `aftersight-config`, `aftersight-fs`.

Dependencies forbidden: `aftersight-secrets`, `aftersight-scrub`, and everything above them.

### aftersight-secrets

Encrypted credential store. Phase 0 holds the desktop app's admin-token reference and, later, provider API keys. Values are `secrecy::SecretString`. Names match `^[a-z0-9_.-]{1,64}$`.

Public API sketch:

```rust
fn put(name: &str, value: SecretString) -> Result<(), CoreError>;
fn get(name: &str) -> Result<Option<SecretString>, CoreError>;
fn delete(name: &str) -> Result<(), CoreError>;
fn list_names() -> Result<Vec<String>, CoreError>;
struct SecretRef; // resolved only at the point of use
```

The file is `secrets.db`, SQLCipher with `KeyClass::Secrets`, and each value is additionally sealed with XChaCha20-Poly1305 and a name-bound AAD. Wipe destroys the wrapping key and deletes the file. Overwriting bytes on APFS is not the wipe mechanism.

Dependencies allowed: `aftersight-core`, `aftersight-config`, `aftersight-fs`, `aftersight-crypto`.

Dependencies forbidden: `aftersight-scrub` and everything above rank 4.

### aftersight-scrub

Secret and PII detectors and redaction. It runs inline, before persistence, and it is deterministic.

Public API sketch:

```rust
fn scrub(text: &str, level: ScrubLevel) -> Scrubbed; // text, spans, counts
fn scrub_url(url: &str) -> String;   // strip userinfo; strip query values except a harmless allowlist
fn scrub_title(title: &str) -> String; // scrub, then truncate to 512 chars
trait Detector { fn detect(&self, text: &str) -> Vec<Span>; }
```

Labels include passwords, API keys, JWTs, private-key blocks, cards (Luhn), IBANs, email, phone, SSN, OTP, high-entropy tokens, well-known vendor key shapes, connection strings, and BIP-39 seed phrases. Replacement text is `[REDACTED:<LABEL>]`. Overlapping spans merge. The function does not panic on Unicode. Output is idempotent.

Dependencies allowed: `aftersight-core`, `aftersight-config`, `aftersight-fs`, `aftersight-crypto`. In practice this crate should need only `aftersight-core`.

Dependencies forbidden: `aftersight-secrets` and everything above rank 4.

### aftersight-db

SQLCipher capture database, migrations, the single writer, FTS5 search, and retention. See [ADR 0004](adr/0004-single-db-writer.md).

Public API sketch:

```rust
struct DbWriter; // one task, bounded mpsc of 1024 WriteCmd values
enum WriteCmd { InsertFrame, UpsertApp, StartSession, EndSession, InsertAudit,
                ForgetRange, ShredSegment, TokenCreate, TokenRevoke, TokenTouch }
struct DbReader; // pool of 4, PRAGMA query_only=ON, cancellable
fn search(q: SearchQuery) -> Result<SearchPage, CoreError>;
fn forget(from_ts: i64, to_ts: i64) -> Result<(), CoreError>;
fn forget_last(minutes: u32) -> Result<(), CoreError>;
```

Open with `PRAGMA key` using the raw `db_key` hex form, then `cipher_memory_security=ON`. A wrong key or a corrupt file returns `WrongKeyOrCorrupt` and does not replace the file. Pragmas: WAL, `synchronous=NORMAL` (`FULL` for schema and meta), `foreign_keys=ON`, `busy_timeout=5000`, `secure_delete=ON`, `temp_store=MEMORY`, `trusted_schema=OFF`.

Migrations are embedded SQL, forward-only, transactional, and checksummed. SQL uses bound parameters only. The writer batches up to 64 inserts or 250 ms. Capture uses `try_send` and treats `Full` as backpressure. `SQLITE_IOERR`, `CORRUPT`, `FULL`, and `NOTADB` move the writer to a terminal `Faulted` state. A lock file in the data directory keeps a second writer from opening the database.

Search never passes raw user text to FTS5 `MATCH`. A forget writes `forget_requests` first so a crash can resume, then deletes rows, FTS entries, and media, and shreds a segment key when the whole segment is covered.

Dependencies allowed: ranks 0 through 4, except `aftersight-secrets` (stricter ban).

Dependencies forbidden: `aftersight-secrets`, `aftersight-capture`, and everything above capture.

### aftersight-capture

Platform-neutral pipeline and the traits a backend implements. No ScreenCaptureKit, Accessibility, or Vision calls in this crate. See [ADR 0005](adr/0005-a11y-first-ocr-fallback.md) and [ADR 0007](adr/0007-macos-first.md).

Public API sketch:

```rust
trait ScreenSource { fn list_monitors(&self) -> Vec<Monitor>;
                     fn capture(&self, id: MonitorId, deadline: Instant) -> Result<Frame, CoreError>; }
trait TextSource { fn focused_text(&self, deadline: Instant) -> Result<AxSnapshot, CoreError>; }
trait OcrEngine { fn recognize(&self, image: &Image, deadline: Instant) -> Result<Vec<TextBlock>, CoreError>; }
trait TriggerSource { fn triggers(&self) -> impl Stream<Item = Trigger>; }
trait SystemState { fn is_screen_locked(&self) -> bool; fn is_paused(&self) -> bool; fn is_sleeping(&self) -> bool; }

enum CaptureState { Stopped, Starting, Running, Paused, Degraded, Faulted }
// Faulted -> Running requires an explicit resume
```

Stages are tasks: Trigger, Gate, Grab, Diff, Text, Scrub, Encode+Encrypt, DbWriter. OCR uses a pool of two threads. Triggers inside 300 ms coalesce. Each monitor keeps `min_interval_ms` between captures. A stage that misses its deadline drops that frame from processing and counts the drop. Mock trait implementations are part of this crate's test surface.

The gate drops a frame when capture is paused, the screen is locked or sleeping, the app is excluded, the window title matches an exclusion glob, the window is private, a secure field is focused, ScreenCaptureKit reports DRM, or the disk is under pressure. Metadata decisions happen before any pixels are captured.

Frame diff downscales in place to 64×36 grayscale and skips when the dHash Hamming distance is at most 4 and the accessibility text hash is unchanged.

Dependencies allowed: ranks 0 through 5.

Dependencies forbidden: `aftersight-capture-macos`, `aftersight-api`, `aftersight-daemon`, `aftersight-cli`.

### aftersight-capture-macos

macOS implementations of the capture traits: ScreenCaptureKit, the Accessibility API, Vision OCR, NSWorkspace, and permission checks. Every OS call that can hang has a timeout. `unsafe` requires a `// SAFETY:` comment and a test.

Public API sketch:

```rust
struct MacScreenSource;      // SCScreenshotManager, hard timeout 2s, rebuild after a wedge
struct MacTextSource;        // AX walk, messaging timeout 0.25s, total deadline 300ms
struct MacOcrEngine;         // VNRecognizeTextRequest, on device, deadline 3s
struct MacTriggerSource;    // NSWorkspace, AXObserver, idle tick; no CGEventTap
struct PermissionMonitor;    // polls every 5s; at most one pipeline restart per 30s
```

Screen Recording is requested only when the user asks during onboarding, never at daemon startup. Accessibility revoked moves the pipeline to `Degraded(NoAx)` and OCR continues. Screen Recording revoked moves it to `Faulted(PermissionRevoked)` until the user re-grants and something calls resume.

Excluded bundle ids are applied on the `SCContentFilter` so those pixels never enter the process. Password fields (`AXSecureTextField`) are never read. A focused secure field sets `contains_secure_field` and the gate drops the whole frame. Private and incognito windows set `is_private_window`.

Dependencies allowed: ranks 0 through 6.

Dependencies forbidden: `aftersight-api`, `aftersight-daemon`, `aftersight-cli`.

### aftersight-api

Authenticated local HTTP API. See [ADR 0003](adr/0003-local-api-transport.md), [ADR 0014](adr/0014-api-token-and-peer.md), [ADR 0015](adr/0015-phase0-routes.md), and [ADR 0016](adr/0016-cli-session-doctor-export.md).

Public API sketch:

```rust
fn serve(cfg: ApiConfig, deps: ApiDeps) -> Result<RunningApi, CoreError>;
// client module, the only surface the CLI may use:
struct SearchQuery { q, from, to, app, limit, cursor }
struct SearchHit { frame_id, ts, app, window_title, snippet, rank }
struct FrameMeta { /* scrubbed fields, no key material */ }
struct TokenSummary { id, name, scope, created_at, last_used_at } // no secret
```

Default transport is a Unix socket at `runtime_dir/aftersight.sock`, mode `0600`, parent `0700`. The peer uid must match the daemon. Optional TCP binds `127.0.0.1` only and rejects a Host header other than `127.0.0.1:<port>` or `localhost:<port>`.

Every route requires a scoped bearer token except `GET /v1/ping`, which returns `{"ok":true}` and no captured data. On the Unix socket, `POST /v1/tokens` with no `Authorization` header is the local user: the peer uid was checked at accept. TCP still requires an admin bearer for that route. Scopes are `read`, `control`, and `admin`. Tokens are stored as HMAC-SHA256 under `token_hmac_key` and compared in constant time. Control and admin requests, frame image fetches, and MCP calls append to `audit_log` with an HMAC chain under `audit_key`.

`GET /v1/search`, `/v1/timeline`, `/v1/frames/{id}`, and `/v1/apps` return scrubbed captured data labeled `untrusted`. `GET /v1/frames/{id}/image` decrypts one JPEG at a time per token. `GET /v1/events` is a websocket. The bearer is a `Sec-WebSocket-Protocol` value, and the server selects the protocol `aftersight`. A `token` query parameter is rejected. Event payloads are ids, times, and static reasons. `PATCH /v1/settings` refuses a weaker privacy, retention, or capture setting unless `confirm_weaken` is true, and that change is audited by field name. The daemon stores the desktop admin bearer in the secrets store and hands it to a same-uid peer that asks `POST /v1/session` with `client: "desktop"` ([ADR 0018](adr/0018-desktop-app.md)). `aftersight token create` prints a new bearer once and does not write it to a file.

Bodies are at most 64 KB. Request timeout is 10 s, search timeout 5 s, concurrency 32, per-token rate 20 rps with burst 40. Responses send `Cache-Control: no-store` and a CSP of `default-src 'none'`. Error JSON is `{code, message}` and contains no paths, SQL, or captured text. CORS is not permissive. A foreign `Origin` is rejected. Non-JSON content types on bodies are rejected.

Captured content returned to clients is data. The MCP server wraps it again as untrusted.

`GET /v1/permissions`, `POST /v1/permissions/request`, and `POST /v1/capture/test` serve the desktop app's onboarding through an `Onboarding` trait the daemon implements: live permission state, a prompt shown by the daemon (the process macOS grants), and one test frame through the full privacy pipeline. `GET /v1/health` includes the user pause. See [ADR 0018](adr/0018-desktop-app.md).

`GET /v1/storage` reports data-folder usage against the storage cap. `POST /v1/data/delete-all` (admin, exact confirmation phrase, audited before it acts) holds capture, destroys the master key, removes the data and log folders, and exits so launchd starts a fresh daemon with capture off. The daemon fills it through a `DataEraser` trait. The desktop app pages a whole day of the timeline in Rust (`timeline_day`) for its scrubber and filmstrip. See [ADR 0019](adr/0019-phase0-screens-storage-delete-all.md).

`POST /v1/mcp/search`, `/v1/mcp/frame-text`, `/v1/mcp/recent-activity`, and `/v1/mcp/apps` serve `aftersight mcp`. They accept a read-scoped bearer and nothing else: control and admin get 403. Each applies the MCP bounds (limit clamped to 20, default window 24 h, window clamped to 30 days, 8 KiB of text, 240 minutes of activity), drops apps in `mcp.excluded_bundle_ids`, scrubs text, titles, and URLs again with `aftersight-scrub` at the current scrub level, and appends an `mcp.<tool>` audit row with an argument hash and a result count. A failed audit write fails the call. See [ADR 0017](adr/0017-mcp-server.md).

The OpenAPI 3.1 document is built from the handlers with utoipa. Request and response bodies are typed structs in `wire.rs`, and handlers serialize those, so the schema and the wire format share one definition. A finishing pass adds what the route table and `ErrorCode` own: `x-aftersight-scope` and the bearer requirement on each operation, its audit action and deadline, and every error response it can return, each pointing at a per-code error schema. `GET /v1/openapi.json` (read scope) serves it. `packages/client-ts/openapi.json` is a committed copy written by `just openapi`, and a test fails when the copy is stale. `tests/contract.rs` calls every operation against a real server, probes bounds on both sides, and validates every response against the document with the `jsonschema` crate. An undocumented status or field fails the test.

Dependencies allowed: ranks 0 through 6. The client types live in this crate.

Dependencies forbidden: `aftersight-capture-macos`, `aftersight-daemon`, `aftersight-cli`.

### aftersight-daemon

The `aftersightd` binary. It constructs the Keychain store, the databases, the macOS backends, the pipeline, the supervisor, and the API. It is the only crate that names `aftersight-capture-macos`.

Public API sketch: process entry, plus `HealthReport` filled for `GET /v1/health`. On a first run (no `settings.toml`) it writes the defaults with capture off; the app turns capture on at the end of onboarding. It never captures the app's own bundle, `com.aftersight.app`. The supervisor watches `last_frame_persisted_at` and `last_trigger_at`. Triggers arriving with nothing persisted for 120 s while `Running` mark `Degraded(Stalled)` and restart the pipeline once, with backoff. Below 5 GB free the daemon degrades (lower JPEG quality, idle captures off). Below 2 GB it enters `Faulted(DiskFull)` and stops. A database fault is `Faulted(DbFault)`. Three crashes within 10 minutes start the next process in `Stopped(CrashLoop)`. `SIGTERM` stops triggers, drains for at most 5 s, flushes the writer, checkpoints the WAL, and ends the session row.

Dependencies allowed: every workspace crate except `aftersight-cli`.

Dependencies forbidden: `aftersight-cli`.

### aftersight-cli

The `aftersight` binary, including `aftersight mcp`. It talks to the daemon only over the Unix socket, through `LocalClient` in the API client module. Tokens are not accepted on argv. The bearer is `AFTERSIGHT_TOKEN` when that is set. Otherwise it is the CLI session the daemon returns to a same-uid peer from `POST /v1/session` (see [ADR 0016](adr/0016-cli-session-doctor-export.md)). Commands, `--json` shapes, and exit codes (0 ok, 1 error, 2 usage, 3 daemon unavailable, 4 permission) are documented in [CLI.md](CLI.md). The MCP server uses a read-scoped token and wraps every text result in `untrusted_screen_content`. It has no tool that writes, deletes, pauses, exports, or fetches images.

Commands: `status`, `start`, `stop`, `restart`, `pause`, `resume`, `forget`, `search`, `token`, `doctor`, `mcp`, `export`. Export writes mode `0600`, warns that the output is unencrypted, and writes an audit row through `POST /v1/export` before it reads any frame. `doctor` combines local socket and directory checks with `GET /v1/doctor`. It is read-only unless `--repair`, and repair never deletes data. `start`, `stop`, and `restart` drive the launchd agent `com.aftersight.daemon`. `forget` asks for confirmation unless `--yes`. Captured text printed to a terminal has control characters replaced. `mcp` serves the MCP tools on stdio. See [ADR 0017](adr/0017-mcp-server.md) and [CLI.md](CLI.md#mcp-server).

Dependencies allowed: `aftersight-core`, and the client module of `aftersight-api`.

Dependencies forbidden: `aftersight-daemon`, `aftersight-db`, `aftersight-capture`, `aftersight-capture-macos`, `aftersight-crypto`, `aftersight-secrets`, `aftersight-scrub`, `aftersight-fs`, `aftersight-config`.

### Phase 1 crates (skeletons)

These exist with a crate header and their unsafe-code attributes only. They have no dependencies and no behaviour yet, and nothing in Phase 0 calls them.

| Crate | Purpose | Unsafe code |
| --- | --- | --- |
| `aftersight-models` | Model manifest, pinned hashes, offline verification of local model files. Never downloads. | forbidden |
| `aftersight-governor` | Admission for background work by CPU, memory, battery, and thermal budget. Never delays screen capture. | forbidden |
| `aftersight-audio` | Platform-neutral audio pipeline: voice activity, segmentation, local transcription traits. Off by default; raw audio is never stored. | only in the `ffi` module; the crate root denies it and every other module has `#[forbid(unsafe_code)]` |
| `aftersight-embed` | Local embeddings of scrubbed text for semantic search. | forbidden |
| `aftersight-audio-macos` | macOS audio backend. Empty library on other platforms (the `aftersight-capture-macos` pattern). | allowed on macOS with `unsafe_op_in_unsafe_fn` and `undocumented_unsafe_blocks` denied; forbidden elsewhere |
| `aftersight-llm` | Local model runtime over stored, scrubbed text. The `cloud-providers` feature is a `compile_error!`. | forbidden |

## Desktop app and TypeScript client

`apps/desktop` is Tauri 2 with React 18, TypeScript (strict), Vite, Tailwind, Radix UI primitives, and Zustand, built with bun. `src-tauri` is its own Cargo workspace and follows the CLI's dependency rule: `aftersight-core` and `aftersight-api` only.

- The webview loads no remote URLs. The CSP has `script-src 'self'` and `style-src 'self'`, with no `unsafe-inline` or `unsafe-eval`.
- The webview reaches the daemon only through the app's 20 commands. They are declared in the app manifest and granted by `capabilities/main.json`, with event listen and unlisten. No shell, fs, http, process, or global-shortcut plugin permission is granted.
- Each command validates its input in Rust, then calls the daemon over the Unix socket with the `desktop.admin` bearer. The bearer is fetched from `POST /v1/session` and held in Rust memory only. The webview never sees it or the master key, and the app never opens the secrets store or the keychain.
- Frame images use `aftersight-frame://localhost/<id>`, a Rust protocol handler that checks the id format, asks the daemon to decrypt that one frame, and sets `Cache-Control: no-store`.
- External links are named, not passed as URLs.
- Release builds have no devtools and no context menu.
- Captured text is rendered as text nodes; a lint rule forbids HTML sinks.

The app registers `aftersightd` as a login item with `SMAppService` from the plist in its bundle (`KeepAlive`, `ThrottleInterval` 30), so recording continues after the app quits. The menu-bar icon shows Recording, Paused, Degraded, or Faulted with a reason, and offers Pause 15 min, Pause 1 h, Resume, Forget last 15 min (with a confirmation), Open, and Quit. The global pause shortcut is the daemon setting `ui.pause_shortcut`, ⌥⌘P by default.

First-run onboarding:

1. Start the service.
2. Explain what is and is never captured.
3. Choose excluded apps, prefilled with the defaults.
4. Explain, request, and verify Screen Recording, then Accessibility. Both prompts run in the daemon.
5. Run one test capture, and show its image and its scrubbed text.
6. Turn continuous capture on.

See [ADR 0018](adr/0018-desktop-app.md).

`packages/client-ts` is a Node and Bun client for the CLI's scripts, the MCP server, tests, and external tools. The webview does not use it: it talks to Rust over Tauri IPC and never holds a token. Types are generated from the committed `openapi.json` with openapi-typescript. The client requires a token at construction, sends it only in `Authorization`, and redacts it from `inspect`, `JSON.stringify`, and errors. It speaks HTTP over the Unix socket or `127.0.0.1`, maps each `AS-API-*` code to a typed error class, and treats response bodies as untrusted data. CI fails when the generated types differ from `openapi.json`.

## Phase 0 boundaries

Audio, semantic search, Windows and Linux capture, a plugin runtime, and sync are later phases. Traits and key classes above are the seams those phases extend. Phase 0 does not implement them.

Clean-room rule: see [ADR 0001](adr/0001-license.md). No code is copied from source-available screen-memory projects.
