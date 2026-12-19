# Releasing

How a version goes from `main` to testers. Design:
[ADR 0020](adr/0020-release-signing-and-updates.md). Key handling and
compromise: [SECURITY.md](SECURITY.md).

## One-time setup

### 1. Updater key

```sh
scripts/release/updater-keygen.sh ~/aftersight-updater-key   # outside the repo
```

It prints the public key and the `gh secret set` commands. Then:

- Put the public key in `apps/desktop/src-tauri/tauri.conf.json` →
  `plugins.updater.pubkey`, replacing `UPDATER_PUBLIC_KEY_NOT_SET`, and commit.
  The release build fails until this is done.
- Store the private key and its password as secrets (below), make two
  encrypted offline copies, then delete the key directory.

### 2. Apple credentials

- **Developer ID Application certificate:** in Keychain Access, export it with
  its private key as a `.p12` with a strong password. `base64 -i cert.p12 | pbcopy`.
- **Signing identity:** the exact name, for example
  `Developer ID Application: Your Name (TEAMID1234)`.
- **Notary API key:** App Store Connect → Users and Access → Integrations →
  Team Keys, role **Developer**. Download the `.p8` once; note the key ID and
  issuer ID. `base64 -i AuthKey_XXXX.p8 | pbcopy`.

### 3. GitHub `release` environment

Repository → Settings → Environments → **New environment** `release`:

- **Required reviewers:** the maintainers. Every release run waits for one.
- **Deployment branches and tags:** "Selected", tag pattern `v*.*.*`.
- **Secrets:**

| Secret | Value |
| --- | --- |
| `APPLE_CERTIFICATE_P12_BASE64` | base64 of the `.p12` |
| `APPLE_CERTIFICATE_PASSWORD` | its password |
| `APPLE_SIGNING_IDENTITY` | `Developer ID Application: … (TEAMID)` |
| `APPLE_TEAM_ID` | the 10-character team ID |
| `APPLE_API_KEY_ID` | notary key ID |
| `APPLE_API_ISSUER` | notary issuer ID |
| `APPLE_API_KEY_P8_BASE64` | base64 of the `.p8` |
| `TAURI_SIGNING_PRIVATE_KEY` | contents of the updater private key file |
| `TAURI_SIGNING_PRIVATE_KEY_PASSWORD` | its password |

Also enable **private vulnerability reporting** (Settings → Code security) and
protect `main` and `v*` tags so only maintainers can push them.

## Cutting a release

1. On `main`, set the version everywhere: workspace `Cargo.toml`,
   `apps/desktop/src-tauri/Cargo.toml`, `tauri.conf.json`,
   `apps/desktop/package.json`, `packages/client-ts/package.json`; run
   `cargo check` in both workspaces to refresh the lockfiles.
2. Move the `CHANGELOG.md` section from `Unreleased` to the date. That section
   becomes the release notes and the in-app update notes (keep it under 4,000
   characters).
3. `just release-check X.Y.Z` (versions, deny, audit, vet), then merge.
4. `git tag -s vX.Y.Z && git push origin vX.Y.Z`.
5. The **Release** workflow runs CI, waits for a reviewer, then builds, signs,
   notarizes, staples, makes the updater package and `latest.json`, the SBOMs,
   and `SHA256SUMS`, and opens a **draft** release.
6. Verify the draft (next section), then publish it. Publishing makes
   `releases/latest/download/latest.json` point at it, which is when installed
   copies can see the update.

## Verifying a draft before publishing

Download every asset into an empty folder:

```sh
shasum -a 256 -c SHA256SUMS
hdiutil attach Aftersight_X.Y.Z_aarch64.dmg
codesign --verify --deep --strict --verbose=2 /Volumes/Aftersight/Aftersight.app
codesign -d --entitlements - /Volumes/Aftersight/Aftersight.app          # empty
codesign -dv /Volumes/Aftersight/Aftersight.app/Contents/MacOS/aftersightd 2>&1 | grep -E 'Identifier|flags|TeamIdentifier'
spctl --assess --type execute --verbose /Volumes/Aftersight/Aftersight.app   # source=Notarized Developer ID
xcrun stapler validate Aftersight_X.Y.Z_aarch64.dmg
xcrun stapler validate /Volumes/Aftersight/Aftersight.app
(cd /path/to/repo/apps/desktop/src-tauri && cargo run -q --example verify-update -- \
   ~/Downloads/rel/Aftersight.app.tar.gz ~/Downloads/rel/Aftersight.app.tar.gz.sig X.Y.Z)
jq . latest.json      # version X.Y.Z, url on github.com/…/download/vX.Y.Z/, signature present
ls *.cdx.json         # five SBOMs, including aftersight-models.cdx.json
```

Install it over the previous version on a test Mac and use **Settings →
Updates → Check for updates** from the previous version once it is published.

## Updater tamper and downgrade test (local HTTPS)

**Automated:** `scripts/release/updater-local-test.sh` runs every case below
against the app's real update code (`check_for_update`, then
`update::verify_pending`, which is everything `install_update` does before
`install`) and exits non-zero on any mismatch. Run it whenever `update.rs` or
the plugin changes. The manual procedure below goes one step further and
installs into a real app.

Run before the first release and whenever `update.rs` or the updater plugin
version changes. It uses a throwaway key and a test build that also accepts
packages from `https://localhost:<port>` (`updater-local-test` feature;
`check-release.sh` refuses such a build, so it cannot ship).

```sh
T=$(mktemp -d); cd apps/desktop
# 1. Throwaway key and a trusted local certificate (mkcert adds its CA to your keychain).
bunx tauri signer generate --ci -p test -w "$T/test.key"
mkcert -install && mkcert -cert-file "$T/cert.pem" -key-file "$T/key.pem" localhost
PUB=$(cat "$T/test.key.pub")
CFG="{\"plugins\":{\"updater\":{\"pubkey\":\"$PUB\",\"endpoints\":[\"https://localhost:8443/latest.json\"]}}}"

# 2. The installed app: 0.1.0, test key, local endpoint.
bun run app:build -- --bundles app --features updater-local-test --config "$CFG"
ditto src-tauri/target/release/bundle/macos/Aftersight.app /Applications/Aftersight.app

# 3. The update: the same app built as 0.1.1, packaged and signed.
bun run app:build -- --bundles app --features updater-local-test \
  --config "$(jq -c '.version="0.1.1"' <<<"$CFG")"
(cd src-tauri/target/release/bundle/macos && COPYFILE_DISABLE=1 tar -czf "$T/good.tar.gz" Aftersight.app)
export TAURI_SIGNING_PRIVATE_KEY="$(cat "$T/test.key")" TAURI_SIGNING_PRIVATE_KEY_PASSWORD=test
bunx tauri signer sign --app-version 0.1.1 "$T/good.tar.gz"

# 4. Serve $T over HTTPS on 8443.
python3 -c "import http.server,ssl,os; os.chdir('$T'); s=http.server.HTTPServer(('localhost',8443),http.server.SimpleHTTPRequestHandler); c=ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER); c.load_cert_chain('$T/cert.pem','$T/key.pem'); s.socket=c.wrap_socket(s.socket,server_side=True); s.serve_forever()" &
```

Write `$T/latest.json` for each case (template:
`{"version":V,"notes":"test","pub_date":"2026-01-01T00:00:00Z","platforms":{"darwin-aarch64":{"signature":SIG,"url":URL}}}`),
then in the installed app press **Check for updates** (and **Install** where
offered):

| Case | Manifest | Expected |
| --- | --- | --- |
| Good update | `0.1.1`, `good.tar.gz.sig`, `https://localhost:8443/good.tar.gz` | offered, installs, app restarts as 0.1.1 (then reinstall 0.1.0 for the rest) |
| Tampered package | as above, but serve a copy of `good.tar.gz` with one byte flipped | offered; install **refused** (signature) |
| Downgrade | `0.0.9`, any signature | **not offered** ("up to date") |
| Same version | `0.1.0` | **not offered** |
| Pre-release to stable | `0.2.0-rc.1` | **not offered** |
| Relabelled old build | the 0.1.0 app tarred and signed with `--app-version 0.1.1`, manifest `0.1.1` | install **refused** (package is 0.1.0) |
| Signed version mismatch | `0.1.2` with `good.tar.gz.sig` (signed as 0.1.1) | install **refused** (signed version) |
| Wrong key | `0.1.1`, package signed by a second throwaway key | install **refused** (signature) |
| Plain HTTP / other host | url `http://localhost:8443/…` or `https://127.0.0.1:8443/…` | install **refused** (not on the release server) |

Record the results in [SECURITY_REVIEW_PHASE0.md](SECURITY_REVIEW_PHASE0.md),
then delete `/Applications/Aftersight.app`, `$T`, and the mkcert CA
(`mkcert -uninstall`) if you do not otherwise use it.

## If a release is bad

Installed copies never go back a version, so the fix is always forward:

1. Delete or un-publish the bad release so `latest.json` stops pointing at it
   (`latest` then falls back to the previous release, which copies on the bad
   version will not take, being older).
2. Release X.Y.(Z+1) with the fix as soon as possible; copies on the bad
   version will be offered it.
3. If the bad release is a security problem, follow SECURITY.md and publish an
   advisory telling testers what to do meanwhile.
