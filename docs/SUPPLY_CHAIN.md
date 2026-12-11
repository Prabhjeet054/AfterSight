# Supply chain

What gates a release, what ships with it, and what is still taken on trust.
Decision record: [ADR 0020](adr/0020-release-signing-and-updates.md).

## Gates

All run in CI's `security` job (`.github/workflows/ci.yml`) on every push and
pull request, and the release workflow runs that whole workflow first, so a
release cannot be built past a failing gate.

| Tool | Checks | Config |
| --- | --- | --- |
| `cargo deny check` (root and `apps/desktop/src-tauri`) | advisories, licenses (allow-list), banned crates, sources (crates.io only, no git deps) | `deny.toml`, `apps/desktop/src-tauri/deny.toml` |
| `cargo audit` (both lockfiles) | RustSec advisories; fails on a vulnerability, warns on unmaintained/yanked | defaults |
| `cargo vet --locked` | every crate in the root workspace is audited by us or an imported auditor, or explicitly exempted | `supply-chain/` |
| `bun install --frozen-lockfile` | the frontend installs exactly the locked versions | `apps/desktop/bun.lock` |
| `gitleaks` (checksum-verified download) | no secret committed | CI |

Not yet gated: JavaScript advisories (`bun audit` or `osv-scanner` on
`bun.lock`). The frontend's 52 production packages are listed in its SBOM;
adding an advisory gate is a follow-up.

State on 2026-12-11: `cargo deny` clean for both workspaces (duplicate-version
warnings only, in the desktop tree). `cargo audit`: no vulnerabilities; two
allowed "unmaintained" warnings, RUSTSEC-2026-0441 `pin-utils` (through axum)
and RUSTSEC-2026-0543 `chrono` (through tauri), neither reachable with
untrusted input in our use.

## cargo vet

Imported audit sets: Bytecode Alliance, Embark Studios, Google, ISRG, Mozilla,
ZcashFoundation (`supply-chain/config.toml`). Exemptions fell from 346 to 239
after the imports.

```
Vetting Succeeded (106 fully audited, 1 partially audited, 239 exempted)
```

Coverage of the dependency trees that matter most (crates reachable from each;
some overlap):

| Scope | Crates | Audited (own or imported) | Exempted |
| --- | --- | --- | --- |
| crypto: `aftersight-crypto`, `aftersight-secrets`, `aftersight-db` (SQLCipher) | 65 | 19 | 46 |
| capture: `aftersight-capture`, `aftersight-capture-macos` | 109 | 31 | 78 |
| api: `aftersight-api`, `aftersight-daemon` | 146 | 38 | 108 |

**Exempted is not audited.** The core crypto crates are still exempted:
`chacha20poly1305`, `chacha20`, `poly1305`, `aead`, `hkdf`, `zeroize`,
`getrandom`, `rand`, `digest`, `security-framework-sys`, `rusqlite`,
`libsqlite3-sys` (SQLCipher), `openssl-sys`. The RustCrypto crates are widely
reviewed and the versions are pinned, but nobody in this project has read them.

### Audit backlog, in order

Small diffs against versions an imported auditor already certified come first,
then full inspections of the crypto and capture core:

1. Diffs: `crypto-common` 0.1.6→0.1.7, `zeroize` 1.9.1→1.9.2, `rand` 0.9.4→0.9.5, `sha1`, `cpufeatures`.
2. Inspect (lines): `chacha20poly1305` 0.9.0 (1,185), `hkdf` 0.12.4 (1,410), `aead`, `poly1305`, `chacha20` (2,422).
3. Inspect: `security-framework-sys` (2,599), `objc2-screen-capture-kit` (2,998), `jpeg-encoder`.
4. Inspect: `axum-core`, `hyper-util`, `tower` (the local API surface).
5. `openssl-sys` (11,776; build glue for vendored OpenSSL used only by SQLCipher).

Record each with `cargo vet certify <crate> <version>` (criteria
`safe-to-deploy`), which removes its exemption. `cargo vet suggest` prints the
current list (run it without `--locked`; with it, cargo-vet 0.10.4 panics).

A new dependency fails `cargo vet --locked` until it is audited or exempted; an
exemption added for a crypto, capture, or API crate needs a line in the pull
request saying why it cannot be audited now.

The desktop workspace (`apps/desktop/src-tauri`, about 500 crates, mostly Tauri
and WebKit bindings) is gated by deny and audit but not yet by vet.

## SBOMs

`scripts/release/sbom.sh` writes CycloneDX 1.5 JSON for each shipped binary
and the frontend:

| File | Source | Components (0.1.0 build) |
| --- | --- | --- |
| `aftersightd.cdx.json` | `cargo cyclonedx`, `aftersight-daemon` | 183 |
| `aftersight-cli.cdx.json` | `cargo cyclonedx`, `aftersight-cli` | 200 |
| `aftersight-desktop.cdx.json` | `cargo cyclonedx`, src-tauri | 357 |
| `aftersight-frontend.cdx.json` | `scripts/release/js_sbom.py`: production dependency closure from `bun.lock` | 52 |

They are attached to every GitHub release with `SHA256SUMS`, which covers the
DMG, the updater tarball and signature, `latest.json`, and the SBOMs.

## Pinning

- Rust: `Cargo.lock` committed for both workspaces; every build uses `--locked`.
  The updater path is pinned exactly (`tauri-plugin-updater = "=2.14.1"`,
  `minisign-verify = "=0.3.2"`), so changing it is a reviewed manifest change,
  not a lockfile refresh. The RustCrypto crates use caret ranges
  (`chacha20poly1305 = "0.10"`, `hkdf = "0.12"`); the lockfile and `cargo vet`
  catch any version change.
- Frontend: `bun.lock`, `--frozen-lockfile`.
- Actions: every `uses:` is pinned to a commit SHA, updated by Dependabot.
- Toolchain: `rust-toolchain.toml`.
