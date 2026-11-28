# ADR 0008: Key hierarchy and rotation

## Status

Accepted.

## Context

The capture database, the credential database, and every screenshot have to be unreadable without a key that is not stored next to them ([ADR 0002](0002-encryption-at-rest.md)). One 256-bit master key in the macOS Keychain is the root. Everything else is derived or wrapped from it, so a copy of the data directory is still ciphertext.

Rotation has to be possible. Re-encrypting every screenshot when the master key changes would be slow and easy to interrupt. SQLCipher can re-key a database in place. Media needs a different shape: a key that survives master rotation.

A test double that holds the master key in process memory is useful, and it is also the build that must never ship. The release daemon has to fail compilation if that double is enabled.

## Decision

The master key is 32 bytes from the operating-system RNG. `MacKeychainStore` saves it as a generic password, service `com.aftersight.master`, account `current`, with accessibility `kSecAttrAccessibleWhenUnlockedThisDeviceOnly` and iCloud synchronization off. The item is unavailable while the device is locked, and it is not copied to another device. Callers read key bytes only through `with_key`. `MasterKey`, `DerivedKey`, and `SegmentKey` have no `Debug` and no `Serialize`, and their destructors zeroize the bytes.

HKDF-SHA256, with an empty salt, derives the working keys. The info string is `aftersight/v1/<class>/<context>`. Classes are `db`, `media-root`, `secrets`, `token-hmac`, and `audit`. `media-segment` also mixes in the segment id as 8 big-endian bytes. The same inputs always derive the same key.

A key-check value, `HMAC-SHA256(master, "aftersight-kcv")`, is stored beside the data. It is not a secret. On startup the daemon compares it before opening a database:

- The stored check is not 32 bytes: the record is corrupt. Stop. Do not create a database.
- The check does not match: the master key is wrong. Stop. Do not create a database over the existing file.
- The check matches and the database still fails to open: the file is corrupt. Stop. Do not create a replacement.

`InMemoryStore` exists only when the crate is built for tests or with the `test-keystore` feature. Enabling that feature in a release build is a compile error inside `aftersight-crypto`, so `cargo build -p aftersight-daemon --release --features aftersight-crypto/test-keystore` fails.

### Rotation in Phase 0

Rotation is two-phase so a crash cannot replace the Keychain item before the data is re-keyed.

1. `rotate_master` generates the next master key and stores it as account `pending`. The current item stays. The call returns both keys. If `pending` already exists, startup and a new rotation both fail closed with "key rotation is incomplete".
2. Derive the old and new database keys (`db`). Re-key SQLCipher with `PRAGMA rekey` from the old raw key to the new raw key. Do this for the capture database and the credential database (`secrets`).
3. Derive the old and new media roots (`media-root`). For each segment, `rewrap_segment_key` opens the wrapped key with the old root and seals the same segment key with the new root. Media files are not rewritten.
4. Store the new key-check value.
5. `commit_rotation` writes the pending key over `current` and deletes `pending`.

`abort_rotation` deletes `pending` and leaves `current`. That is valid only when step 2 has not run. After a crash the daemon does not guess which phase finished. It stops and waits for an explicit commit or abort.

### Wrapped segment keys

Each segment gets a random 32-byte key, sealed with XChaCha20-Poly1305 under the media root. The blob is version `1`, a 24-byte nonce, then ciphertext and tag. Associated data is `aftersight/v1/wrapped-segment/` plus the segment id, so a blob cannot be opened for a different segment. The database stores the blob on the segment row. Deleting that blob crypto-shreds the segment: the media files become unreadable even if they remain on disk until a later sweep. The HKDF class `media-segment` remains available; Phase 0 media encryption uses the wrapped random key, because that key does not change when the master key does.

## Consequences

- A copied data directory does not contain the master key. Opening it on another Mac fails the key check.
- Wrong key and corrupt data are different errors. Neither path creates a fresh database.
- Master rotation re-keys two SQLCipher files and rewrites wrapped segment keys. Screenshot bytes stay as they are.
- Crypto-shredding a segment is deleting its wrapped key ([ADR 0002](0002-encryption-at-rest.md)).
- The release daemon cannot be built with the in-memory store. Tests use that store, or SQLCipher with a key that never goes into the login keychain.
- Another operating system needs its own `KeyStore`. The info strings, the key-check label, and the wrapped-key layout stay.

## Alternatives

- Derive the media key with HKDF from the master and the segment id, and re-encrypt every file on rotation. The files are large, the rotation is long, and a crash in the middle leaves a mix of old and new ciphertext. A wrapped random key makes rotation a database update.
- One Keychain item, overwritten at the start of rotation. A crash after the overwrite and before `PRAGMA rekey` leaves data that the new key cannot open and the old key no longer exists. The pending item keeps the old key until commit.
- Store the key-check value as a secret. It is an authenticator, not key material. Keeping it next to the database is what makes "wrong key" detectable without trying to create a new file.
- A release feature flag that selects the in-memory store for development. That flag is the one that gets left on. The compile error removes the choice.
