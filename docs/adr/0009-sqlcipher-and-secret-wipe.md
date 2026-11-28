# ADR 0009: SQLCipher build and secret wipe

## Status

Accepted.

## Context

The capture database and the credential database are SQLCipher ([ADR 0002](0002-encryption-at-rest.md)). Prompt 11 names two ways to build it: `bundled-sqlcipher-vendored-openssl`, or `bundled-sqlcipher` with CommonCrypto on macOS. The credential store in `aftersight-secrets` is the first crate that opens a database, so the build choice lands here. Prompt 11 uses the same choice.

Wipe has a second constraint. Overwriting a file is not a shred on APFS: the filesystem is copy-on-write, and a crash or a snapshot can keep the old blocks. The wipe has to make the live files unreadable without pretending those blocks were erased.

## Decision

`rusqlite` is built with `bundled-sqlcipher-vendored-openssl`. SQLCipher and OpenSSL are compiled from source. Linux CI does not need a system `libssl`, and macOS does not take a different crypto backend from Linux. The cost is a longer first build.

`aftersight-db` links this same feature. It does not switch the capture database to CommonCrypto.

The credential database opens in this order:

1. Refuse a symlink at the database path.
2. `PRAGMA cipher_memory_security = ON` so key material in the SQLite allocator is wiped.
3. `PRAGMA key = "x'<64 hex chars>'"` using the raw 32-byte derived key. No passphrase KDF. The hex string is zeroized after the pragma. It is never logged, and SQLite errors are replaced with a static message so the key cannot ride out in an error string.
4. `SELECT count(*) FROM sqlite_master`. Failure means the key is wrong or the file is corrupt. Return an integrity error and leave the file unchanged. Do not create a replacement over it.
5. Then `journal_mode=WAL`, `synchronous=FULL`, `secure_delete=ON`, `temp_store=MEMORY`, `trusted_schema=OFF`, and a 5 second busy timeout.

The capture database uses the same raw-key pragma and the same refusal to replace a file that did not open. Its order follows the architecture: refuse a symlink, set a 5 second busy timeout, `PRAGMA key`, then `cipher_memory_security = ON`, then `SELECT count(*) FROM sqlite_master`. Failure is `DbError::WrongKeyOrCorrupt`. Operating pragmas are WAL, `foreign_keys=ON`, `secure_delete=ON`, `temp_store=MEMORY`, and `trusted_schema=OFF`, with `synchronous=NORMAL`. Migrations and `schema_meta` writes run at `synchronous=FULL`, then the connection returns to `NORMAL`.

`secrets.db` uses `KeyClass::Secrets` with an empty context as that raw key. Each value is also sealed with XChaCha20-Poly1305. The seal key is a random 32-byte key stored in `secret_meta` inside the database, and the associated data is `aftersight/v1/secret-value/` plus the secret's name. A value blob moved onto another name fails authentication. Master rotation re-keys the SQLCipher pages with `PRAGMA rekey` to the new derived secrets key. The inner seal key rides along inside those pages, so the value blobs are not rewritten.

Wipe drops the connection, zeroizes the in-memory seal key, and deletes `secrets.db`, `secrets.db-wal`, and `secrets.db-shm`. It does not overwrite file contents. The derived key has no on-disk wrapping of its own: it is HKDF from the master key. Deleting the files removes the only ciphertext on this machine. A copy that was taken earlier can still be opened with the same master key. Destroying the master key is what makes that copy unreadable, and it also makes the capture database unreadable, so wipe does not destroy the master.

## Consequences

- `aftersight-db` links the same `rusqlite` feature. A second SQLCipher build is not introduced.
- The first CI build compiles OpenSSL. Later builds use the cargo cache.
- Wipe is fast and honest about APFS. Callers that need a copied `secrets.db` to die as well have to destroy the master key, and they have to accept that the capture database dies with it.
- `PRAGMA rekey` is sufficient for credential rotation. Value blobs stay sealed under the inner key.

## Alternatives

- `bundled-sqlcipher` plus CommonCrypto on macOS. Avoids vendoring OpenSSL on the Mac, and splits the crypto provider from Linux. Two backends means two ways for `PRAGMA key` to be wrong.
- System OpenSSL. Smaller builds, and a missing `-dev` package fails CI in a way that looks like an application bug.
- Overwrite `secrets.db` with zeros before unlink. APFS does not promise those zeros replace the old blocks. The code would look like a shred and not be one.
- A random SQLCipher key wrapped in a sidecar file. Deleting the sidecar would crypto-shred a leftover database file without destroying the master. Rotation would re-wrap that key instead of `PRAGMA rekey`, which [ADR 0008](0008-key-hierarchy.md) already assigns to both databases. The derived key stays the SQLCipher key.
