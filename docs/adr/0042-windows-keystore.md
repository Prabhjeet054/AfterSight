# ADR 0042: Windows keystore: TPM-wrapped master key via CNG, DPAPI fallback

## Status

Accepted (Phase 2 design, Prompt 02). Plan number: "ADR 0020". Implemented by P2-05. P2-05 records the exact `windows`-crate API names and signatures it used, verified against current Microsoft documentation, in an "As built" section here.

## Context

On macOS the 256-bit master key lives in the login Keychain with `kSecAttrAccessibleWhenUnlockedThisDeviceOnly` ([ADR 0008](0008-key-hierarchy.md)). Windows has no exact equivalent. Two options exist without extra software:

- **DPAPI** (`CryptProtectData` in user scope) encrypts a blob with a key derived from the user's logon credentials. It is always available. Any process running as the same user can call `CryptUnprotectData` on the blob; the optional entropy value is a speed bump, not a secret, because it ships in our binary.
- **The Microsoft Platform Crypto Provider** (CNG over the TPM) can hold a non-exportable key per user. Wrapping the master key with it binds the data to this machine's TPM: copying the data directory and the DPAPI-equivalent secrets to another machine is useless. A same-user process can still ask the TPM to unwrap while the user is logged in.

Neither protects against same-user malware (T16). TPM wrapping does protect against offline copies of the disk and the user profile (T08), which DPAPI alone does not if the attacker also has the user's password.

## Decision

1. **Preferred:** on first run, create a non-exportable RSA or ECDH key in the Microsoft Platform Crypto Provider for the current user and use it to wrap the 32-byte master key. Store the wrapped blob at `data_dir\keys\master.wrapped` with an owner-only protected DACL ([ADR 0041](0041-platform-abstraction-and-conformance.md) `SecurePerms`).
2. **Fallback:** when there is no TPM or the provider errors at creation time, wrap with DPAPI in user scope with `CRYPTPROTECT_UI_FORBIDDEN` and a fixed application entropy value.
3. `KeyStore::kind()` reports `Tpm` or `Dpapi`. Health, `aftersight doctor` and the onboarding screen show it, so the user knows which protection they have.
4. **No silent downgrade.** A data directory created with TPM wrapping whose key later fails to unwrap (TPM cleared, motherboard replaced, BitLocker recovery) is `KeyUnavailable` with recovery guidance. The daemon never falls back to DPAPI and never creates a new key for an existing data directory.
5. The master key is held in `zeroize`/`secrecy` buffers as on macOS (S5). The data directory is `%LOCALAPPDATA%\Aftersight`, never Roaming, so the wrapped blob does not follow a roaming profile.
6. Delete-all removes the TPM key and the wrapped blob (crypto-shred, P2-29).

## Consequences

- TPM-backed installs cannot be restored on another machine from a file backup. This matches "ThisDeviceOnly" on macOS and is documented in TESTERS.md and PLATFORM_SUPPORT.md.
- DPAPI-only machines (no TPM 2.0, some VMs) have weaker offline protection; the UI says so.
- Same-user malware can unwrap through the TPM or DPAPI while the user is logged in. This is the same boundary as macOS (T16, T51).
- Clearing the TPM loses the data, by design. Recovery means delete-all and a fresh start.

## Alternatives

- **Windows Credential Manager (`CredWrite`).** Rejected: stored under the same DPAPI protection with no TPM binding, and items can roam with enterprise credential roaming.
- **DPAPI only.** Rejected as the default: no hardware binding. Kept as the fallback.
- **Windows Hello / `KeyCredentialManager`** (user-presence gated key). Rejected for Phase 2: it would prompt at every daemon start, and the daemon must start at logon without UI. Revisit for an optional "require Hello to open history" mode later.
- **A passphrase mode as on Linux.** Not offered by default; Windows always has DPAPI. Could be added if users ask.
