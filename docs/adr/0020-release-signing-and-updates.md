# ADR 0020: Release signing, entitlements, updates, and supply chain

## Status

Accepted. Extends [ADR 0018](0018-desktop-app.md).

## Context

Phase 0 goes to early testers as a downloaded app. That needs four things the
repository did not have: a build macOS will run without warnings, a way to ship
fixes, evidence of what is inside each build, and a gate that stops a release
with a known-vulnerable or unreviewed dependency. Each one is also a new way in:
a signing key, an update channel, and a release pipeline with secrets.

## Decision

### Signing and notarization

`scripts/release/macos-sign.sh` signs inside-out with the Developer ID
Application certificate, `--options runtime --timestamp`, then notarizes with
`notarytool` (App Store Connect API key) and staples the app, then builds,
signs, notarizes, and staples the DMG, and runs `spctl`. The bundled daemon is
signed with the identifier `com.aftersight.daemon`, so its Screen Recording and
Accessibility grants (keyed on identifier plus team) survive updates and even a
certificate replacement within the team.

Secrets come only from the environment of the GitHub `release` environment; the
certificate goes into a temporary keychain that the script deletes on exit, and
the script refuses to run under `set -x`. `--adhoc` signs locally with no
secrets for checks, and the result is labelled as not distributable.

### Entitlements: none

`entitlements/Aftersight.entitlements` is an empty dictionary, and the signing
script refuses a list of entitlements outright:
`cs.allow-jit`, `cs.allow-unsigned-executable-memory`,
`cs.disable-library-validation`, `cs.allow-dyld-environment-variables`,
`cs.disable-executable-page-protection`, `cs.debugger`, and `get-task-allow`.
After signing it checks every Mach-O for the runtime flag, the team, a secure
timestamp, and an empty entitlement set.

Why nothing is needed:

- **WebKit JIT** runs in the system's WebContent process, which carries its own
  entitlements; the app process does not JIT.
- **Library validation** stays on: the app loads only system frameworks and its
  own code (`otool -L` shows nothing outside `/System` and `/usr/lib`).
- **Keychain**: the master key is in the login (file-based) keychain with
  `kSecAttrAccessibleWhenUnlockedThisDeviceOnly` and no access group, which
  needs no `keychain-access-groups` entitlement (ADR 0008).
- **Screen Recording and Accessibility** are TCC grants, not entitlements.
- The app is not sandboxed (ADR 0018), so no sandbox entitlements apply.

Adding any entitlement needs a new ADR that says what breaks without it.

### Updates

`tauri-plugin-updater` 2.14.1, used only from Rust: the webview gets two
commands, `check_for_update` and `install_update(version)`, and no `updater:*`
permission. A test pins that the only plugin is `updater` and that its
configuration has exactly `pubkey`, `endpoints`, and `requireSignedVersion`.

- **Trust root:** one minisign Ed25519 public key compiled in through
  `tauri.conf.json`. The private key exists only in the `release` environment
  secrets and offline backups. A distribution build fails
  (`check-release.sh` with `AFTERSIGHT_DISTRIBUTION=1`) while the key is the
  placeholder.
- **Endpoint:** `https://github.com/Prabhjeet054/AfterSight/releases/latest/download/latest.json`.
  Package URLs must be HTTPS on `github.com`, with no port or userinfo, checked
  before download (the plugin itself only warns on plain HTTP).
- **Signature before install:** `download` verifies the signature over the
  exact bytes, and `requireSignedVersion` checks that the version in the signed
  trusted comment equals the announced one.
- **No downgrades,** in three places: the comparator offers only a strictly
  newer version and never a pre-release to a stable build; the signed version
  ties the package to its version; and before install the app reads
  `CFBundleShortVersionString` from the package's own `Info.plist` and refuses
  it unless it equals the announced version and is newer than the running one.
- **Only on request:** nothing checks in the background. The user presses
  "Check for updates", sees the version and notes (rendered as text), and
  confirms "Install and restart". The daemon is restarted through
  `SMAppService` after install.
- `scripts/release/updater-artifacts.sh` signs the stapled app's tarball and
  then verifies it with `examples/verify-update.rs` (same checks as the app)
  before writing `latest.json`.

Rotation and compromise are in [SECURITY.md](../SECURITY.md).

### Supply chain

- `cargo deny` and `cargo audit` (both lockfiles) and `cargo vet --locked` run
  in CI's security job; the release workflow calls CI first, so a failing
  gate blocks the release.
- `cargo vet` is initialized with imported audits from Bytecode Alliance,
  Embark, Google, ISRG, Mozilla, and ZcashFoundation; everything not yet
  audited is an explicit exemption. Scope and the audit backlog are in
  [SUPPLY_CHAIN.md](../SUPPLY_CHAIN.md).
- Every release carries CycloneDX 1.5 SBOMs for `aftersightd`, the CLI, the
  desktop binary, and the frontend's production dependency closure, plus
  `SHA256SUMS`.
- Builds set `SOURCE_DATE_EPOCH` from the tagged commit and remap source paths;
  what is and is not reproducible is in
  [REPRODUCIBLE_BUILDS.md](../REPRODUCIBLE_BUILDS.md).

### Release pipeline

`.github/workflows/release.yml` runs on `v*.*.*` tags: the full CI workflow,
a version check (`scripts/release/check-version.sh`), then a macOS build job in
the `release` environment (build, `check-release.sh`, sign, notarize, updater
artifacts, SBOMs, checksums), then a job that verifies the checksums and opens
a **draft** release. A maintainer publishes it by hand. Actions are pinned to
commit SHAs.

## Consequences

- Testers get a notarized app and a DMG that open without Gatekeeper warnings,
  and fixes through a verified update path.
- Rotating the updater key takes one release signed with the old key. Losing
  the key means everyone reinstalls from the DMG.
- **Residual:** the updater trusts the minisign key, not the Developer ID
  signature of the downloaded bundle; a leaked updater key plus control of the
  release page would be enough to ship code. Phase 1: before install, check
  that the extracted bundle satisfies the running app's designated requirement
  (same team ID). Until then the release page is protected by GitHub account
  security and the `release` environment's required reviewers.
- **Residual:** most crypto, capture, and API dependencies are exempted, not
  audited, in `cargo vet`. The backlog is ordered in SUPPLY_CHAIN.md.
