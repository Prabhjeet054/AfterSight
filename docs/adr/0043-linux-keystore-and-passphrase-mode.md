# ADR 0043: Linux keystore: Secret Service, with an explicit passphrase mode

## Status

Accepted (Phase 2 design, Prompt 02). Plan number: "ADR 0021". Implemented by P2-08, which records the chosen crate (`oo7` or `secret-service`), its version, and the Argon2id parameters in an "As built" section.

## Context

Linux desktops store secrets through the freedesktop Secret Service API over D-Bus (gnome-keyring on GNOME, KWallet on KDE Plasma, KeePassXC and others elsewhere). The default collection is unlocked at login with the user's password. Once unlocked, **any process of the same user on the session bus can read any item**: there is no per-application access control in gnome-keyring or KWallet. Sandboxed apps (Flatpak) go through the Secret portal instead, which gives each app its own secret.

Some sessions have no Secret Service at all: headless machines, minimal window managers (bare Sway, i3) and containers. A plaintext key file would be the easy fallback and is forbidden (S1).

## Decision

1. **Default:** one Secret Service item, label "Aftersight master key", attributes `{app: aftersight, v: 1}`, holding the 32-byte master key. Prefer a maintained, pure-Rust client that also supports the Secret portal for sandboxed installs.
2. **Locked collection** → `Availability::Locked`. The daemon asks the service to unlock (the service shows its own prompt) and keeps capture stopped until it is unlocked. It never creates a new key because the old one is unreachable.
3. **No Secret Service** → `Availability::Missing`. The desktop app offers an explicit **passphrase mode**: Argon2id (at least 256 MiB memory; parameters recorded here by P2-08) derives a key that wraps the master key; the wrapped blob lives in the data directory with `0600`. The passphrase is asked by the desktop app at login, passed to the daemon over the local socket, held only in a `secrecy` box, and the unwrapped key lives in `mlock`ed memory. There is **no "remember passphrase"** option. The daemon disables core dumps (`PR_SET_DUMPABLE 0`).
4. `KeyStore::kind()` reports `SecretService` or `Passphrase`; health and `doctor` show it. Switching modes is an explicit re-wrap in settings (`platform.linux.keystore`), never automatic.
5. Delete-all removes the Secret Service item or the passphrase-wrapped blob (P2-29).

## Consequences

- With Secret Service, every same-user process can read the master key while the session is unlocked (T54). This is weaker than macOS, where Keychain items carry an access list, and is stated plainly in THREAT_MODEL.md and PLATFORM_SUPPORT.md.
- Passphrase mode is stronger against other same-user processes reading a stored key, but a same-user process can still read daemon memory via `ptrace` unless Yama `ptrace_scope` restricts it, and forgetting the passphrase loses all data.
- Passphrase mode means the daemon cannot start capturing until the user types the passphrase after each login.

## Alternatives

- **Plaintext or obfuscated key file.** Rejected: S1.
- **libsecret via C bindings.** Acceptable but not preferred: adds a C dependency and `unsafe` FFI for something pure-Rust clients do.
- **TPM 2.0 via tpm2-tss.** Rejected for Phase 2: many Linux desktops lack access to `/dev/tpmrm0` without group changes, and requiring the `tss` group conflicts with "no system changes". Revisit later.
- **KWallet-specific API.** Rejected: KWallet implements the Secret Service API in current Plasma versions; one code path is enough.
