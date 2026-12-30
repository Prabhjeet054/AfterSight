# ADR 0051: Lens packages, signing and capabilities

## Status

Accepted (Phase 2 design, Prompt 02). Plan number: "ADR 0029". Implemented by P2-16 (package, trust, install, update, revocation, uninstall), P2-17 (capability broker and host checks), P2-18 (SDK, CLI, first-party lenses), P2-27 (consent screens).

## Context

The runtime ([ADR 0050](0050-lens-runtime-wasmtime-wit.md)) limits what a lens *can* do; this ADR decides what a lens *may* do and who may ship one. Without signing, anyone who can write a file can replace a trusted lens. Without declared capabilities, a lens could quietly gain network access in an update. Without a revocation path, a compromised publisher key stays trusted forever (T50).

## Decision

1. **Package:** `.alens`, a deterministic tar (sorted entries, fixed mtimes) of `manifest.toml`, `component.wasm`, `README.md`, optional `icon.png` (at most 64 KB, decoded and re-encoded on install) and `signature` (Ed25519 over the SHA-256 of a canonical encoding of the other files). Path traversal, absolute paths and symlinks in the tar are refused; the manifest parser and tar reader are fuzzed.
2. **Manifest:** reverse-DNS id, name, semver version, publisher key id, description, `min_host_version`, `wit_version`, triggers, and capabilities, each with a plain-English purpose shown at install:
   `read:screen`, `read:audio`, `read:memory`, `read:people`, `storage`, `suggest`, `schedule:daily|hourly`, `egress:<exact hostname>` (no wildcards), `llm:local`. `act:*` is reserved and always refused.
3. **Trust:** the first-party publisher key is compiled in. Other publisher keys are added explicitly by the user (Settings → Lenses → Trusted publishers, fingerprint shown) and stored in `trusted_publishers`. Unsigned packages install only with `lenses.allow_unsigned = true` (env can never set it), and then can **never** be granted `egress:*`, `read:audio` or `read:people` (S18).
4. **Install:** verify signature and hashes → parse the manifest with strict limits → check that the component's imports match the declared capabilities (no `egress` import without an `egress:*` capability) → consent screen listing capabilities, hosts and the residual-risk text → on approval, store the package encrypted, create the per-lens key (`KeyClass::Lens(LensId)`), record `granted_caps` (optional capabilities can be unticked).
5. **Host checks:** every host call checks `granted_caps` first and returns a typed error outside them (never a trap that could hide it). `read:screen` excludes MCP-excluded and local-only apps; `read:audio` shows "Speaker N" unless `read:people`; `read:memory` excludes person entities; data returned is scrubbed, bounded and marked untrusted. Storage `sources` must be ids the lens actually received. Suggestions are re-scrubbed, plain text, must cite received ids, are labelled with the lens name, and are rate-limited. Egress goes through the outbound pipeline, preview or a lens-specific grant, and the ledger as `lens:<id>`. `llm:local` uses the local engine only.
6. **Update:** same publisher key required; any new capability or new egress host requires re-consent, and the old version keeps running until then. Downgrades are refused.
7. **Revocation:** a signed revocation list (same publisher key) fetched only when the user checks for updates, through the broker; a revoked lens is disabled and quarantined with a reason.
8. **Uninstall:** delete the package and its storage rows, crypto-shred the lens key, delete (default) or keep its suggestions, audit.

## Consequences

- A lens's power is visible at install and cannot grow silently.
- A trusted publisher whose key is stolen can ship a malicious update within the already-granted capabilities without re-consent (T50). Revocation reaches users only when they check for updates.
- A lens granted `egress:<host>` and read access can always encode what it reads and send it to that host; the outbound scrubber catches some encodings, not all (T49). The consent screen says this in plain words.
- No public marketplace in Phase 2: users install files they obtained themselves.

## Alternatives

- **Unsigned packages with a warning.** Rejected as the default: a warning is not a control. Allowed only behind a setting, with the most dangerous capabilities never grantable.
- **Wildcard egress hosts.** Rejected: `*.example.com` includes any subdomain someone else can take over.
- **Capabilities granted at first use (runtime prompts).** Rejected: prompt fatigue, and background lenses have no UI to prompt from.
- **Publisher keys from a central server.** Rejected for Phase 2: needs an Aftersight service in the trust path; the marketplace is Phase 3.

## As built (P2-16)

Code: `crates/aftersight-lens/src/package/` (formats, verification) and `crates/aftersight-lens/src/manager.rs` (`LensManager`: install, update, revocation, uninstall, load). Tests: `crates/aftersight-lens/src/package_tests.rs`. Fuzz targets: `lens_tar`, `lens_manifest`, `lens_package`, `lens_revocation`.

**Tar.** Our own strict ustar reader and writer (no `tar` crate). Allowed entries: `README.md`, `component.wasm`, `icon.png`, `manifest.toml`, `signature`, nothing else. Canonical form only: sorted by name, regular files (`typeflag '0'`), mode `0644`, uid/gid 0, mtime 0, empty user, group, link name and prefix, zero padding, exactly two zero end blocks. The reader refuses anything else, so an accepted archive rewrites byte for byte (the fuzz target checks this). `/`, `\`, `..`, a ustar prefix and control bytes in a name are path traversal; link type flags or a link name are refused; directories, PAX and GNU headers are unknown entries. A package is at most 40 MiB.

**Signature.** The `signature` entry is 80 bytes: the publisher key id (16 bytes) then an Ed25519 signature (64 bytes), verified with `verify_strict`; weak (small-order) public keys are refused. It signs SHA-256 of `"aftersight-lens-package-v1\0"` followed, for each other entry in name order, by `u8 name length | name | u64 big-endian length | SHA-256(content)`. An added, removed or changed entry fails. A key id is the hex of the first 16 bytes of SHA-256(public key); the fingerprint shown to the user is the same 32 hex characters in upper-case groups of four. The manifest's `publisher` must equal the signing key's id, and an unsigned package must not name one.

**First-party key.** Compiled in from `lenses/first-party.pub` (64 hex characters). The repository holds the placeholder `unset`, so no package verifies as first-party until the maintainer sets the real public key (a release step, like the model-manifest key). `LensManager::ensure_first_party` records it in `trusted_publishers` with `added_by = 'builtin'`; a built-in publisher cannot be removed.

**Manifest.** TOML, at most 16 KiB, nesting at most 4, unknown fields refused at every level. `id` reverse-DNS (2–8 lower-case labels, at most 128 bytes); `name` ≤ 64 characters, `description` ≤ 500, each `purpose` ≤ 280, all plain text (no control characters, `<`, `>` or bidirectional controls); `version` semver without build metadata; `min_host_version` is compared with the running build; `wit_version` must be `0.1.0`. At most 16 capabilities (no duplicates, each with `purpose` and optional `optional = true`), at most 4 egress hosts (exact lower-case DNS names, never an IP literal or wildcard), 1–8 distinct triggers (`manual`, `meeting_ended`, `episode_ended`, `schedule:daily`, `schedule:hourly`); a schedule trigger needs the matching capability. Any `act` capability is `reserved_capability`.

**Imports versus capabilities.** The component is compiled and its imports read before consent: `aftersight:lens/egress` needs an `egress:<host>`, `query` needs a `read:*`, `storage` and `suggest` need theirs; `log`, `clock`, `types` and `wasi:random` need none; any import outside the world fails. `llm:local` has no interface in WIT 0.1.0 yet.

**Icon.** Decoded with a 1 MiB decoder limit, at most 256×256, no animation, expanded to 8-bit colour and re-encoded as RGBA8 PNG, which drops every ancillary chunk (text, EXIF, ICC). The file itself must be at most 64 KiB.

**Unsigned.** Opened only with `lenses.allow_unsigned`. A required `egress:*`, `read:audio` or `read:people` makes the package uninstallable (`not_grantable`); an optional one is shown unticked and greyed out, and is refused if ticked anyway. `load` passes the signed flag to `GrantedCaps`, which enforces the same rule again at run time.

**Install.** `inspect` writes nothing and returns a `LensPlan`: the verified package, a `ConsentItem` per capability (purpose, optional, grantable, new in this update), the egress hosts, the fingerprint and residual-risk texts (`RISK_SANDBOX`; `RISK_EXFILTRATION` when the lens can both read and send; `RISK_UNSIGNED`). `install(plan, granted)` requires every required capability, allows any optional ones and nothing undeclared, then: a `lenses` row in state `disabled` / reason `installing` → a random per-lens key wrapped under the lens root (`wrap_lens_key`) → the package (and the re-encoded icon) written ASM1-encrypted under that key, content type 3 `LensPackage`, bound to the lens id, to `<data>/lenses/<lens id>/<wasm sha256>.alens` → `activate_lens` stores the 73-byte wrapped key, enables the lens and audits `lens_install`. On any failure the row and files are removed.

**Update.** Same publisher key id (`publisher_changed`) and a strictly greater version (`downgrade`, also for the same version). The diff is against the capabilities the installed version *declared*: any added capability or egress host, or a capability that became required without being granted, sets `needs_reconsent`. Without re-consent `update` refuses (`consent_mismatch`) and the old version is still what `load` returns. With it, the new file is written, then `update_lens` swaps the row only if it is still at the planned version (`stale` otherwise), audits `lens_update`, and the old package and compiled-cache entry are deleted.

**Revocation.** A list is `aftersight-revocation-v1 <128 hex signature>\n` followed by a TOML body: `publisher` (key id), `sequence`, and `[[revoked]]` entries with `id`, `versions` (`["*"]` or exact versions) and a `reason` code. The signature is by the publisher's own key over SHA-256 of `"aftersight-lens-revocation-v1\0"` + body. `check_revocations(&dyn RevocationFetcher)` fetches each trusted publisher's `revocation_url` (HTTPS, set when the publisher is trusted); the daemon implements the fetcher over the egress broker with `Purpose::UpdateCheck` and calls it only when the user checks for updates. A list must have a sequence above the stored `revocation_seq` (no replay or rollback) and can only quarantine that publisher's lenses, each with `state_reason = 'revoked:<reason>'` and a `lens_quarantine` audit row. `set_lens_state` never lifts a quarantine; reinstalling is the only way back.

**Uninstall.** One transaction: delete the lens's `lens_storage` rows, set `wrapped_key` to NULL (crypto-shred), delete its suggestions (`source = 'lens:<id>'`) unless `lenses.keep_suggestions_on_uninstall` (new, default false), delete the row, audit `lens_uninstall` (`ok` or `ok_kept_suggestions`). Then the package directory and the compiled-cache entry are deleted; any file left behind is unreadable without the key.

**Schema (migration 0015).** `lenses.state_reason` (`installing`, `user`, `failures`, `revoked:<code>`; the runtime's five-trap quarantine now sets `failures`); `trusted_publishers.revocation_url` and `revocation_seq`.

**Not in P2-16.** The consent screen and Settings → Lenses → Trusted publishers are UI (P2-27). Daemon and API wiring of `LensManager`, including the broker-backed `RevocationFetcher`, is P2-17/P2-24. The `lens build` / `lens sign` tooling is P2-18. Real first-party key: maintainer step before release.
