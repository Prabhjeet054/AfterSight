# ADR 0002: Encryption at rest

## Status

Accepted.

## Context

Aftersight stores screenshots and the text on those screens. That corpus can include typed passwords, 2FA codes, bank pages, health portals, and private messages. The files will be copied by backups, left behind in a data directory, and opened by anyone who can read the user's account if we store them in plaintext.

SQLite is the index. Screenshot bytes are a separate set of files. Both have to be unreadable without the master key, including to a second local account and to a tool that ignores our file permissions.

A switch that turns encryption off for development or tests will be the configuration that gets copied into a release. The master key lives in the macOS Keychain ([architecture](../ARCHITECTURE.md)). This ADR decides the on-disk formats and the rule that they are always on.

## Decision

Encryption at rest is always on. There is no plaintext mode, in debug or in release.

The capture database and the credential database are SQLCipher. The daemon opens them with `PRAGMA key` set to the raw 32-byte derived key in hex form (`x'<hex>'`), with no passphrase KDF, because the key is already 256 bits from the OS RNG. `cipher_memory_security` is on. If the key is wrong or the file is corrupt, open fails and the file on disk is left unchanged.

Screenshot bytes use XChaCha20-Poly1305 in the ASM1 streaming format: a random per-file nonce, 64 KiB chunks, and associated data covering the header and the frame id. The file is written with an atomic `0600` write. The plaintext JPEG is a buffer in memory, not a file.

Keys come from the OS keychain via HKDF-SHA256. The release daemon cannot be built with the in-memory test keystore.

## Consequences

- A copied `data.db`, `secrets.db`, WAL, or `.asm` file is ciphertext. Plain `sqlite3` cannot open the databases.
- Tests that need a database use SQLCipher with a test key. They do not call a "disable encryption" flag.
- Media encryption has to stay inside the capture-to-searchable budget in [the performance budget](../PERF_BUDGET.md). The stage target for a 400 KB JPEG is under 3 ms on Apple Silicon.
- Crypto-shredding a segment is deleting its wrapped key. The media files can be removed afterward; they are already unreadable.
- `unsafe` in this path lives only in `aftersight-crypto`, with a `// SAFETY:` comment and a test.

## Alternatives

- FileVault only. Full-disk encryption protects a powered-off Mac when it is actually enabled. It does not protect a file copied into a backup, an unlocked session, or a second user who can read a `0644` file. Aftersight does not control whether FileVault is on.
- AES-GCM for media. Works, and it forces a 96-bit nonce discipline across many files. XChaCha20-Poly1305's longer nonce fits a random nonce per file without a shared counter.
- Optional encryption, or a dev mode that stores plaintext. Rejected. That mode becomes the one people run, and the data is too sensitive for a temporary exception.
- Application-layer encryption inside ordinary SQLite pages, instead of SQLCipher. Two designs to audit for the same job. SQLCipher is the database format.
