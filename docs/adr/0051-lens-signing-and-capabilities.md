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
