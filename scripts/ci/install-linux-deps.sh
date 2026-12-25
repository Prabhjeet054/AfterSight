#!/usr/bin/env bash
# System packages the Linux CI jobs need, in one pinned list (Phase 2 Prompt 01).
#
#   sudo scripts/ci/install-linux-deps.sh
#
# Pinned to Ubuntu 24.04 (noble): the package names and the versions apt
# resolves come from that release's archive, and the script refuses any other
# release so a runner-image change fails loudly instead of drifting. The
# installed versions are printed for the job log. Change the list only
# together with the crate that needs it.
set -euo pipefail

EXPECTED_ID="ubuntu"
EXPECTED_VERSION="24.04"

PACKAGES=(
    # Build tools: bindgen for the PipeWire / Tesseract bindings, pkg-config
    # to find the libraries, cmake for the bundled libopus (ADR 0031).
    build-essential
    clang
    cmake
    libclang-dev
    pkg-config
    # ort-sys's build script fetches ONNX Runtime over TLS (ureq + native-tls),
    # which links the system OpenSSL on Linux. SQLCipher's OpenSSL is vendored.
    libssl-dev
    # aftersight-capture-linux / aftersight-audio-linux: portal + PipeWire.
    libpipewire-0.3-dev
    libspa-0.2-dev
    # D-Bus: xdg-desktop-portal, Secret Service, logind, AT-SPI2.
    libdbus-1-dev
    # X11 fallback capture (x11rb with the shm, randr and xfixes extensions).
    libxcb1-dev
    libxcb-randr0-dev
    libxcb-shm0-dev
    libxcb-xfixes0-dev
    # Tesseract OCR.
    libtesseract-dev
    libleptonica-dev
    # The desktop app's WebKitGTK webview (Tauri 2).
    libwebkit2gtk-4.1-dev
)

# shellcheck disable=SC1091
. /etc/os-release
if [[ "${ID:-}" != "$EXPECTED_ID" || "${VERSION_ID:-}" != "$EXPECTED_VERSION" ]]; then
    echo "install-linux-deps: expected $EXPECTED_ID $EXPECTED_VERSION, found ${ID:-?} ${VERSION_ID:-?}" >&2
    exit 1
fi

export DEBIAN_FRONTEND=noninteractive
apt-get update -q
apt-get install -y -q --no-install-recommends "${PACKAGES[@]}"

echo "installed:"
dpkg-query -W -f='  ${Package} ${Version}\n' "${PACKAGES[@]}"
