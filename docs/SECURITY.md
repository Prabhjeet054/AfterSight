# Security policy

## Supported versions

| Version | Supported |
| --- | --- |
| 0.1.x (early testers) | Yes: fixes ship as 0.1.y through the in-app updater |
| `main` | Yes |
| Older tags, forks, local builds | No |

## Reporting a vulnerability

Report privately. Do not open a public issue, pull request, or discussion.

**Use GitHub private vulnerability reporting:**
<https://github.com/Prabhjeet054/AfterSight/security/advisories/new>
(repository → Security → Report a vulnerability). Only the maintainers can read it.

- Say what is affected, the impact, the version (`aftersight --version` or
  Settings → About), and how to reproduce it.
- **Never attach captured frames, captured text, exports, logs with content,
  tokens, passwords, or key material.** If reproducing needs a secret, use a
  fake one. If you believe your own data was exposed, say so and we will tell
  you what to delete; do not send it.
- Test only on machines you own.

We acknowledge within 3 working days, agree a disclosure date with you (90 days
at most, sooner when a fix ships), fix before any public write-up, and credit
you if you want to be named.

## Captured data stays on the device

There is no telemetry, no account, no cloud sync, and no upload of frames,
text, or keys. The daemon has no HTTP client at all (checked in
[SECURITY_REVIEW_PHASE0.md](SECURITY_REVIEW_PHASE0.md)). The only network
request the product makes is the update check, from the desktop app, and only
when you press **Check for updates** in Settings: one HTTPS GET for
`latest.json` from GitHub Releases, then, if you choose to install, the
package. Neither request carries any captured data or identifier beyond what
any HTTPS request to GitHub carries (your IP address and the app's user agent).

## How releases are protected

| Layer | What it guarantees | Where |
| --- | --- | --- |
| Developer ID signature, hardened runtime, notarization, stapled ticket | macOS runs the app only if Apple's notary scanned this exact build and it was signed by our team. No JIT, unsigned memory, library-validation, or debugger entitlements. | `scripts/release/macos-sign.sh`, [ADR 0020](adr/0020-release-signing-and-updates.md) |
| Updater signature (minisign, Ed25519) | The app installs only a package signed by the updater key whose public half is compiled into the app. | `tauri.conf.json` `plugins.updater.pubkey` |
| Signed version | The version is inside the signature (`requireSignedVersion`), so an old, validly signed package cannot be relabelled as new. | `apps/desktop/src-tauri/src/update.rs` |
| No downgrades | Only a strictly newer version is offered; a pre-release is never offered to a stable build; the app also reads the version from inside the package before installing. | `update.rs` (`is_upgrade`, `check_bundle`) |
| HTTPS, one host | Manifest and package URLs must be `https://github.com/...` with no port or userinfo. | `update.rs` (`check_package_url`) |
| Supply chain | `cargo deny`, `cargo audit`, and `cargo vet` gate every release; each release carries CycloneDX SBOMs and `SHA256SUMS`. | [SUPPLY_CHAIN.md](SUPPLY_CHAIN.md) |

To check a download yourself:

```sh
shasum -a 256 -c SHA256SUMS --ignore-missing
codesign --verify --deep --strict --verbose=2 /Applications/Aftersight.app
spctl --assess --type execute --verbose /Applications/Aftersight.app   # "source=Notarized Developer ID"
xcrun stapler validate Aftersight_0.1.0_aarch64.dmg
```

## Keys and who holds them

| Key | Lives in | Never in |
| --- | --- | --- |
| Developer ID Application certificate + password | GitHub Actions secrets of the `release` environment (`APPLE_CERTIFICATE_P12_BASE64`, `APPLE_CERTIFICATE_PASSWORD`); offline backup with the maintainer | the repository, CI logs, any developer laptop keychain other than the maintainer's |
| App Store Connect API key for notarization | `APPLE_API_KEY_P8_BASE64`, `APPLE_API_KEY_ID`, `APPLE_API_ISSUER` (role: Developer) | the repository |
| Updater private key + password | `TAURI_SIGNING_PRIVATE_KEY`, `TAURI_SIGNING_PRIVATE_KEY_PASSWORD`; encrypted offline backup (two copies, separate places) | the repository, any machine after generation |
| Updater public key | `apps/desktop/src-tauri/tauri.conf.json` (committed, public) | — |

The `release` environment is set (in GitHub → Settings → Environments, see
[RELEASING.md](RELEASING.md)) to require a maintainer's approval for each run
and to accept only `v*` tags, so a branch or pull request cannot reach the
secrets. `scripts/release/macos-sign.sh` imports the certificate
into a temporary keychain that is deleted when the script exits, and refuses
to run with shell tracing on.

## Rotating the updater key

The app trusts exactly one updater public key, the one it was built with. A
new key reaches installed copies only through an update signed by the old key.

1. Generate the new pair offline: `scripts/release/updater-keygen.sh <dir outside the repo>`.
2. Put the new **public** key in `tauri.conf.json`, bump the version, and
   release it **signed with the old key** (the old private key is still the
   one in CI secrets). Every copy that installs this release now trusts only
   the new key.
3. Replace `TAURI_SIGNING_PRIVATE_KEY` and its password in the `release`
   environment with the new pair. Every later release is signed with it.
4. Keep the old private key offline until no supported version still trusts
   it, then destroy both copies.

Copies older than the rotation release must install it before they can take
any later update; the release notes say so.

## If the updater private key leaks

A leaked key lets someone sign packages the app accepts. They still have to
serve them from `https://github.com/Prabhjeet054/AfterSight/releases`, so a
leaked key alone is not enough, but assume both may be lost.

1. **Within hours:** delete the secret from the `release` environment, revoke
   every maintainer GitHub token and session, enable required reviewers on the
   environment if not already, and check the repository's releases, tags,
   workflows, and audit log for anything you did not do. Delete any release you
   did not publish.
2. Publish a GitHub Security Advisory telling testers not to install updates
   until the fixed release, and to verify downloads as above.
3. Rotate as described, with one change: the rotation release is still signed
   with the leaked key (it is the only key installed copies trust), so publish
   its SHA-256 in the advisory and ask testers to check it.
4. If the key may have been used, or the repository was also compromised,
   tell testers to **reinstall from the DMG** after verifying it, instead of
   updating in the app.
5. Write up what happened in the advisory once it is fixed.

If the private key is **lost** rather than leaked, no update can reach
installed copies: release normally with a new key and tell testers to
reinstall from the DMG.

## If the Developer ID certificate leaks

1. Revoke it at <https://developer.apple.com/account/resources/certificates>
   and email Apple Product Security (`product-security@apple.com`) to ask for
   notarization tickets of anything you did not ship to be revoked. Revoking
   the certificate makes Gatekeeper refuse **every** build signed with it,
   including good ones, on new launches of quarantined copies.
2. Remove the CI secrets, issue a new certificate under the same team, and
   release again. Because the team ID is unchanged and the daemon keeps the
   identifier `com.aftersight.daemon`, Screen Recording and Accessibility
   grants survive.
3. Publish an advisory with the new release's checksums.

## If the notary API key leaks

Revoke it in App Store Connect → Users and Access → Integrations, replace the
three `APPLE_API_*` secrets, and check the notarization history
(`xcrun notarytool history`) for submissions you did not make. A notary key
cannot sign code by itself.
