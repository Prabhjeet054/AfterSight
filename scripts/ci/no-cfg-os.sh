#!/usr/bin/env bash
# Platform-neutral crates contain no OS conditionals (Master Context v3,
# architecture rule 6). OS code lives in the *-macos, *-windows and *-linux
# crates, the per-OS modules of aftersight-platform, and the daemon (the
# composition root), none of which are scanned here.
#
#   scripts/ci/no-cfg-os.sh
#
# Scans every .rs file and Cargo.toml of the crates below for `target_os`,
# `target_family`, `cfg(unix)` / `cfg(windows)` and their `not(..)` / `cfg!(..)`
# forms, ignoring comment lines. Any hit fails unless the file is in
# GRANDFATHERED with exactly that many hits: those are Phase 1 lines that
# predate this rule, and adding one more to such a file still fails.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"

CRATES=(
    aftersight-capture
    aftersight-audio
    aftersight-embed
    aftersight-vision
    aftersight-adapters
    aftersight-memory
    aftersight-llm
    aftersight-lens
    aftersight-api
)

# path|hits|why. Remove an entry when its lines move behind a platform trait;
# never add one for new code.
GRANDFATHERED=(
    "crates/aftersight-audio/Cargo.toml|1|P1: macOS-only ort (CoreML) and whisper-rs (Metal) build features; dependency selection, no code"
    "crates/aftersight-embed/Cargo.toml|1|P1: macOS-only ort (CoreML) build feature; dependency selection, no code"
    "crates/aftersight-embed/src/onnx.rs|3|P1: CoreML execution provider on Apple silicon (ADR 0036)"
    "crates/aftersight-api/tests/attack.rs|2|P1 test helper: lists listening sockets with lsof (macOS) or /proc (Linux)"
)

pattern='target_os|target_family|(cfg!?|not|any|all)\((unix|windows)\b'

allowed_hits() { # <relative path> -> prints the allowed count, or 0
    local entry
    for entry in "${GRANDFATHERED[@]}"; do
        if [[ "${entry%%|*}" == "$1" ]]; then
            entry="${entry#*|}"
            echo "${entry%%|*}"
            return
        fi
    done
    echo 0
}

failed=0
scanned=0
for crate in "${CRATES[@]}"; do
    dir="$root/crates/$crate"
    if [[ ! -d "$dir" ]]; then
        echo "FAIL crates/$crate: not found (update CRATES in ${BASH_SOURCE[0]})" >&2
        failed=1
        continue
    fi
    while IFS= read -r -d '' file; do
        scanned=$((scanned + 1))
        rel="${file#"$root"/}"
        # Drop comment lines (`//` in Rust, `#` in TOML) before matching.
        hits="$(grep -vE '^[[:space:]]*(//|#[^![])' "$file" | grep -cE "$pattern" || true)"
        allowed="$(allowed_hits "$rel")"
        if ((hits > allowed)); then
            echo "FAIL $rel: $hits OS conditional(s), $allowed allowed; move OS code behind a platform trait" >&2
            grep -nE "$pattern" "$file" | grep -vE '^[0-9]+:[[:space:]]*(//|#[^![])' | sed "s|^|    $rel:|" >&2
            failed=1
        fi
    done < <(find "$dir" -path "$dir/target" -prune -o \( -name '*.rs' -o -name Cargo.toml \) -type f -print0)
done

if ((scanned < 50)); then
    echo "FAIL scanned only $scanned files; the walk is broken" >&2
    failed=1
fi
if ((failed != 0)); then
    exit 1
fi
echo "no OS conditionals in platform-neutral crates ($scanned files)"
