#!/usr/bin/env bash
# Signs, notarizes, and staples Aftersight.app, then builds, signs, notarizes,
# and staples the DMG. See docs/RELEASING.md.
#
#   scripts/release/macos-sign.sh --app <Aftersight.app> --out <dir> [--version X.Y.Z]
#                                 [--no-notarize] [--adhoc | --dev <identity>]
#
# Credentials come from the environment, never from arguments or the repo. In
# GitHub Actions they are encrypted secrets:
#
#   APPLE_CERTIFICATE_P12_BASE64   Developer ID Application certificate and key (.p12, base64)
#   APPLE_CERTIFICATE_PASSWORD     its export password
#   APPLE_SIGNING_IDENTITY         "Developer ID Application: <Name> (<TEAMID>)"
#   APPLE_TEAM_ID                  the 10-character team id
#   APPLE_API_KEY_ID               App Store Connect API key id (notarytool)
#   APPLE_API_ISSUER               its issuer id
#   APPLE_API_KEY_P8_BASE64        the .p8 key, base64
#
# Without APPLE_CERTIFICATE_P12_BASE64 the identity must already be in the
# login keychain (a maintainer's machine). Without the API key variables,
# NOTARY_KEYCHAIN_PROFILE names a `notarytool store-credentials` profile.
#
# --adhoc signs with the ad-hoc identity and skips notarization. It exists to
# test the signing steps and the entitlement and hardened-runtime checks on a
# machine without a Developer ID; its output cannot be distributed.
#
# --dev signs with a stable local identity, such as "Apple Development: <Name>
# (<TEAMID>)", and skips notarization. Use it for a build you run on your own
# Mac. macOS ties Screen Recording, Accessibility, and Microphone grants to the
# code's designated requirement. An ad-hoc signature's requirement is its
# cdhash, so every rebuild drops those grants and capture reports the
# permission as removed. A certificate-based requirement survives rebuilds.
# Its output cannot be distributed either.

set -euo pipefail
umask 077

if [[ $- == *x* ]]; then
  echo "refusing to run with xtrace on: it would print credentials" >&2
  exit 2
fi

die() { echo "macos-sign: $*" >&2; exit 1; }
step() { echo "==> $*"; }

[[ "$(uname -s)" == "Darwin" ]] || die "macOS only"

APP=""
OUT=""
VERSION=""
NOTARIZE=1
ADHOC=0
DEV_IDENTITY=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --app) APP="${2:?}"; shift 2 ;;
    --out) OUT="${2:?}"; shift 2 ;;
    --version) VERSION="${2:?}"; shift 2 ;;
    --no-notarize) NOTARIZE=0; shift ;;
    --adhoc) ADHOC=1; NOTARIZE=0; shift ;;
    --dev) DEV_IDENTITY="${2:?}"; ADHOC=1; NOTARIZE=0; shift 2 ;;
    -h|--help) sed -n '2,30p' "$0"; exit 0 ;;
    *) die "unknown argument: $1" ;;
  esac
done
[[ -n "$APP" && -d "$APP" ]] || die "--app must name an existing .app"
[[ -n "$OUT" ]] || die "--out is required"
mkdir -p "$OUT"
APP="$(cd "$(dirname "$APP")" && pwd)/$(basename "$APP")"
OUT="$(cd "$OUT" && pwd)"

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
ENTITLEMENTS="$ROOT/apps/desktop/src-tauri/entitlements/Aftersight.entitlements"
[[ -f "$ENTITLEMENTS" ]] || die "missing $ENTITLEMENTS"

PLIST="$APP/Contents/Info.plist"
BUNDLE_VERSION="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' "$PLIST")"
[[ -z "$VERSION" || "$VERSION" == "$BUNDLE_VERSION" ]] \
  || die "the app is $BUNDLE_VERSION but --version is $VERSION"
VERSION="$BUNDLE_VERSION"
MAIN_EXE="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleExecutable' "$PLIST")"
BUNDLE_ID="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$PLIST")"
[[ "$BUNDLE_ID" == "com.aftersight.app" ]] || die "unexpected bundle id $BUNDLE_ID"

# Entitlement keys that must never be granted. The only allowed key is the
# Hardened Runtime audio-input entitlement (ADR 0040). Any other key needs
# an ADR and a reviewed change here.
DENIED_ENTITLEMENTS=(
  com.apple.security.cs.allow-jit
  com.apple.security.cs.allow-unsigned-executable-memory
  com.apple.security.cs.disable-library-validation
  com.apple.security.cs.allow-dyld-environment-variables
  com.apple.security.cs.disable-executable-page-protection
  com.apple.security.cs.debugger
  com.apple.security.get-task-allow
)
ALLOWED_ENTITLEMENT="com.apple.security.device.audio-input"

WORK="$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/aftersight-sign.XXXXXX")"
KEYCHAIN=""
ORIGINAL_KEYCHAINS=""
cleanup() {
  if [[ -n "$KEYCHAIN" ]]; then
    if [[ -n "$ORIGINAL_KEYCHAINS" ]]; then
      # shellcheck disable=SC2086
      security list-keychains -d user -s $ORIGINAL_KEYCHAINS >/dev/null 2>&1 || true
    fi
    security delete-keychain "$KEYCHAIN" >/dev/null 2>&1 || true
  fi
  rm -rf "$WORK"
}
trap cleanup EXIT

check_entitlements_file() {
  plutil -lint "$ENTITLEMENTS" >/dev/null || die "entitlements are not a valid plist"
  local key
  for key in "${DENIED_ENTITLEMENTS[@]}"; do
    ! grep -q "$key" "$ENTITLEMENTS" || die "entitlements grant $key (needs an ADR and a reviewed change here)"
  done
  python3 - "$ENTITLEMENTS" "$ALLOWED_ENTITLEMENT" <<'PY' || die "entitlements must grant only $ALLOWED_ENTITLEMENT"
import plistlib, sys
path, allowed = sys.argv[1], sys.argv[2]
with open(path, "rb") as handle:
    granted = plistlib.load(handle)
if granted != {allowed: True}:
    raise SystemExit(1)
PY
}

import_certificate() {
  [[ -n "${APPLE_CERTIFICATE_P12_BASE64:-}" ]] || return 0
  [[ -n "${APPLE_CERTIFICATE_PASSWORD:-}" ]] || die "APPLE_CERTIFICATE_PASSWORD is not set"
  step "Importing the signing certificate into a temporary keychain"
  KEYCHAIN="$WORK/signing.keychain-db"
  local kc_password p12
  kc_password="$(openssl rand -hex 32)"
  p12="$WORK/cert.p12"
  printf '%s' "$APPLE_CERTIFICATE_P12_BASE64" | base64 --decode >"$p12"
  security create-keychain -p "$kc_password" "$KEYCHAIN"
  security set-keychain-settings -lut 3600 "$KEYCHAIN"
  security unlock-keychain -p "$kc_password" "$KEYCHAIN"
  security import "$p12" -k "$KEYCHAIN" -P "$APPLE_CERTIFICATE_PASSWORD" \
    -T /usr/bin/codesign -T /usr/bin/security >/dev/null
  rm -f "$p12"
  security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k "$kc_password" "$KEYCHAIN" >/dev/null
  ORIGINAL_KEYCHAINS="$(security list-keychains -d user | tr -d '"' | xargs)"
  # shellcheck disable=SC2086
  security list-keychains -d user -s "$KEYCHAIN" $ORIGINAL_KEYCHAINS
}

resolve_identity() {
  if [[ -n "$DEV_IDENTITY" ]]; then
    [[ "$DEV_IDENTITY" != "Developer ID Application: "* ]] \
      || die "--dev is for local identities; use the release path for Developer ID"
    security find-identity -v -p codesigning | grep -F "\"$DEV_IDENTITY\"" >/dev/null \
      || die "the --dev identity is not a valid code-signing identity in any keychain"
    IDENTITY="$DEV_IDENTITY"
    return
  fi
  if [[ "$ADHOC" == 1 ]]; then
    IDENTITY="-"
    return
  fi
  IDENTITY="${APPLE_SIGNING_IDENTITY:-}"
  [[ -n "$IDENTITY" ]] || die "APPLE_SIGNING_IDENTITY is not set"
  [[ "$IDENTITY" == "Developer ID Application: "* ]] \
    || die "the identity must be a Developer ID Application certificate"
  [[ -n "${APPLE_TEAM_ID:-}" ]] || die "APPLE_TEAM_ID is not set"
  [[ "$IDENTITY" == *"($APPLE_TEAM_ID)" ]] || die "the identity is not for team $APPLE_TEAM_ID"
  security find-identity -v -p codesigning | grep -F "\"$IDENTITY\"" >/dev/null \
    || die "the signing identity is not in any keychain"
}

is_macho() { file -b "$1" | grep -q '^Mach-O'; }

sign_one() {
  local path="$1" identifier="${2:-}"
  local args=(--force --options runtime --entitlements "$ENTITLEMENTS" --sign "$IDENTITY")
  if [[ "$ADHOC" == 0 ]]; then
    args+=(--timestamp)
  fi
  if [[ -n "$identifier" ]]; then
    args+=(--identifier "$identifier")
  fi
  codesign "${args[@]}" "$path"
}

sign_app() {
  step "Signing nested code (hardened runtime, audio-input entitlement)"
  local found=0 file
  # Inside out: every Mach-O other than the main executable, then the bundle.
  while IFS= read -r -d '' file; do
    if [[ "$file" == "$APP/Contents/MacOS/$MAIN_EXE" ]] || ! is_macho "$file"; then
      continue
    fi
    case "$(basename "$file")" in
      # A stable identifier keeps the Screen Recording and Accessibility
      # grants attached to the daemon across updates.
      aftersightd) sign_one "$file" com.aftersight.daemon ;;
      *) sign_one "$file" ;;
    esac
    echo "    signed ${file#"$APP"/}"
    found=$((found + 1))
  done < <(find "$APP/Contents" -type f -print0 | sort -z)
  [[ -x "$APP/Contents/MacOS/aftersightd" ]] || die "the bundled daemon is missing"
  step "Signing Aftersight.app"
  sign_one "$APP"
  echo "    $found nested binaries"
}

verify_code() {
  local target="$1" info flags team
  codesign --verify --deep --strict --verbose=2 "$target"
  while IFS= read -r -d '' file; do
    is_macho "$file" || continue
    info="$(codesign -dv --verbose=4 "$file" 2>&1)"
    flags="$(sed -n 's/.*flags=\(0x[0-9a-f]*\)(\([^)]*\)).*/\2/p' <<<"$info" | head -1)"
    [[ "$flags" == *runtime* ]] || die "${file#"$APP"/} is not signed with the hardened runtime ($flags)"
    if [[ "$ADHOC" == 0 ]]; then
      team="$(sed -n 's/^TeamIdentifier=//p' <<<"$info")"
      [[ "$team" == "$APPLE_TEAM_ID" ]] || die "${file#"$APP"/} has team $team"
      grep -q '^Timestamp=' <<<"$info" || die "${file#"$APP"/} has no secure timestamp"
    fi
    local granted
    granted="$(codesign -d --entitlements - --xml "$file" 2>/dev/null || true)"
    for key in "${DENIED_ENTITLEMENTS[@]}"; do
      ! grep -q "$key" <<<"$granted" || die "${file#"$APP"/} has $key"
    done
    python3 - "$ALLOWED_ENTITLEMENT" "$granted" <<'PY' || die "${file#"$APP"/} entitlements are not only $ALLOWED_ENTITLEMENT: $granted"
import plistlib, sys
allowed, raw = sys.argv[1], sys.argv[2].encode()
if not raw.strip():
    raise SystemExit(1)
granted = plistlib.loads(raw)
if granted != {allowed: True}:
    raise SystemExit(1)
PY

  done < <(find "$target/Contents" -type f -print0)
}

notary() {
  # Prints the submission JSON. Credentials are passed as files or a profile,
  # never as command-line values.
  local file="$1"
  if [[ -n "${APPLE_API_KEY_ID:-}" ]]; then
    [[ -n "${APPLE_API_ISSUER:-}" && -n "${APPLE_API_KEY_P8_BASE64:-}" ]] \
      || die "APPLE_API_ISSUER and APPLE_API_KEY_P8_BASE64 are required with APPLE_API_KEY_ID"
    local p8="$WORK/AuthKey_${APPLE_API_KEY_ID}.p8"
    printf '%s' "$APPLE_API_KEY_P8_BASE64" | base64 --decode >"$p8"
    xcrun notarytool submit "$file" --key "$p8" --key-id "$APPLE_API_KEY_ID" \
      --issuer "$APPLE_API_ISSUER" --wait --timeout 1h --output-format json
    local status=$?
    rm -f "$p8"
    return $status
  fi
  [[ -n "${NOTARY_KEYCHAIN_PROFILE:-}" ]] \
    || die "set APPLE_API_KEY_ID (CI) or NOTARY_KEYCHAIN_PROFILE (local) to notarize"
  xcrun notarytool submit "$file" --keychain-profile "$NOTARY_KEYCHAIN_PROFILE" \
    --wait --timeout 1h --output-format json
}

notary_log() {
  local id="$1"
  if [[ -n "${APPLE_API_KEY_ID:-}" ]]; then
    local p8="$WORK/AuthKey_${APPLE_API_KEY_ID}.p8"
    printf '%s' "$APPLE_API_KEY_P8_BASE64" | base64 --decode >"$p8"
    xcrun notarytool log "$id" --key "$p8" --key-id "$APPLE_API_KEY_ID" --issuer "$APPLE_API_ISSUER" || true
    rm -f "$p8"
  else
    xcrun notarytool log "$id" --keychain-profile "$NOTARY_KEYCHAIN_PROFILE" || true
  fi
}

notarize_and_staple() {
  local target="$1" submit="$1" result status id
  if [[ -d "$target" ]]; then
    submit="$WORK/$(basename "$target").zip"
    ditto -c -k --sequesterRsrc --keepParent "$target" "$submit"
  fi
  step "Notarizing $(basename "$target")"
  result="$(notary "$submit")" || die "notarytool failed for $(basename "$target")"
  status="$(plutil -extract status raw -o - - <<<"$result" 2>/dev/null || true)"
  id="$(plutil -extract id raw -o - - <<<"$result" 2>/dev/null || true)"
  if [[ "$status" != "Accepted" ]]; then
    echo "$result" >&2
    [[ -n "$id" ]] && notary_log "$id" >&2
    die "notarization of $(basename "$target") ended as '${status:-unknown}'"
  fi
  echo "    accepted ($id)"
  xcrun stapler staple "$target"
  xcrun stapler validate "$target"
}

make_dmg() {
  local dmg="$OUT/Aftersight_${VERSION}_aarch64.dmg" stage="$WORK/dmg"
  step "Building $(basename "$dmg")"
  mkdir -p "$stage"
  ditto "$APP" "$stage/Aftersight.app"
  ln -s /Applications "$stage/Applications"
  rm -f "$dmg"
  hdiutil create -quiet -volname "Aftersight" -srcfolder "$stage" -fs HFS+ -format UDZO -ov "$dmg"
  local args=(--force --sign "$IDENTITY")
  [[ "$ADHOC" == 0 ]] && args+=(--timestamp)
  codesign "${args[@]}" "$dmg"
  DMG="$dmg"
}

gatekeeper() {
  step "Gatekeeper assessment"
  spctl -a -vvv -t exec "$APP"
  spctl -a -vvv -t install "$DMG" || spctl -a -vvv -t open --context context:primary-signature "$DMG"
}

check_entitlements_file
import_certificate
resolve_identity
sign_app
step "Verifying the app signature"
verify_code "$APP"
if [[ "$NOTARIZE" == 1 ]]; then
  notarize_and_staple "$APP"
fi
make_dmg
codesign --verify --strict --verbose=2 "$DMG"
if [[ "$NOTARIZE" == 1 ]]; then
  notarize_and_staple "$DMG"
  gatekeeper
fi

if [[ -n "$DEV_IDENTITY" ]]; then
  # A grant made to the ad-hoc build is keyed to a cdhash this build no longer
  # has. The requirement printed here is what the new grants attach to.
  step "Designated requirements (stable across rebuilds)"
  codesign -d -r - "$APP" 2>&1 | sed -n 's/^designated => /    app:    /p'
  codesign -d -r - "$APP/Contents/MacOS/aftersightd" 2>&1 | sed -n 's/^designated => /    daemon: /p'
fi

step "Done"
echo "    app: $APP"
echo "    dmg: $DMG"
if [[ "$NOTARIZE" == 0 ]]; then
  echo "    NOT notarized: for local checks only, do not distribute"
fi
