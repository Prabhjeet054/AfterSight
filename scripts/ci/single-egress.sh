#!/usr/bin/env bash
# One egress path (Master Context v3, architecture rule 9 and S17): no crate
# but aftersight-egress may depend on an HTTP client or open an outbound
# socket. Replaces the Phase 1 grep test in
# crates/aftersight-models/tests/network_boundary.rs, which allowed
# aftersight-models.
#
#   scripts/ci/single-egress.sh
#
# Two scans over every crate under crates/:
#   1. Cargo.toml: a dependency on an HTTP client crate, or hyper / hyper-util
#      with a client feature.
#   2. Rust sources under src/: outbound socket and client APIs
#      (TcpStream, UdpSocket, ToSocketAddrs, lookup_host, hyper's client, ...).
# Integration tests (tests/) are not scanned: they never ship, and the API's
# tests talk to their own test server. Exemptions are listed below with the
# reason; each names exactly what it may use.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"

EGRESS_CRATE="aftersight-egress"

CLIENT_CRATES='reqwest|ureq|isahc|attohttpc|curl|surf|awc|hyper-rustls|hyper-tls|native-tls'
# hyper / hyper-util with a client feature.
CLIENT_FEATURES='"client"|"client-legacy"'
SOURCE_PATTERNS='TcpStream|UdpSocket|ToSocketAddrs|lookup_host|reqwest|ureq::|isahc|attohttpc|curl::|surf::|hyper::client|hyper_util::client'

# crate|dependency|why: a dependency allowed outside aftersight-egress.
DEP_EXEMPT=(
    "aftersight-models|reqwest|TRANSITIONAL until Phase 2 Prompt 11 moves model downloads onto aftersight-egress"
    "aftersight-api|hyper|the API's own Unix-socket client for the CLI and the app (src/client.rs); never TCP to a remote host"
    "aftersight-llm|hyper|the loopback-only Ollama client (P1-19, ADR 0027): pinned 127.0.0.1/[::1], no DNS, no proxy; Ollama never goes through the broker"
)

# path|patterns (regex)|why: source files allowed to match.
SRC_EXEMPT=(
    "crates/aftersight-api/src/listen.rs|TcpStream|the API listener (exempt by path): it accepts connections, never opens one"
    "crates/aftersight-api/src/client.rs|hyper::client|hyper_util::client|the API's Unix-socket client"
    "crates/aftersight-llm/src/http.rs|hyper::client|TcpStream|the loopback-only Ollama client (P1-19)"
    "crates/aftersight-models-testkit/src/lib.rs|TcpStream|the local HTTPS model host for tests; a dev-dependency only (scripts/check_deps.py)"
)
# Whole crates skipped by the source scan.
SRC_EXEMPT_CRATES=(
    "$EGRESS_CRATE"
    "aftersight-models" # TRANSITIONAL until Phase 2 Prompt 11 (see DEP_EXEMPT)
)

contains() { # <needle> <hay...>
    local needle="$1" item
    shift
    for item in "$@"; do [[ "$item" == "$needle" ]] && return 0; done
    return 1
}

dep_exempt() { # <crate> <dependency>
    local entry
    for entry in "${DEP_EXEMPT[@]}"; do
        [[ "$entry" == "$1|$2|"* ]] && return 0
    done
    return 1
}

src_allowed() { # <relative path> -> prints the allowed regex, or nothing
    local entry rest
    for entry in "${SRC_EXEMPT[@]}"; do
        if [[ "${entry%%|*}" == "$1" ]]; then
            rest="${entry#*|}"
            echo "${rest%|*}"
            return
        fi
    done
}

failed=0
crates=0
files=0
shopt -s nullglob
for dir in "$root"/crates/*/; do
    manifest="${dir}Cargo.toml"
    [[ -f "$manifest" ]] || continue
    crate="$(basename "$dir")"
    crates=$((crates + 1))

    # 1. Dependencies, in any table: `name = ...` or `[...dependencies.name]`.
    while IFS= read -r line; do
        dep="$(sed -E 's/^[[:space:]]*\[[^]]*dependencies\.([A-Za-z0-9_-]+)\].*/\1/; s/^[[:space:]]*([A-Za-z0-9_-]+)[[:space:]]*=.*/\1/' <<<"$line")"
        if [[ "$crate" == "$EGRESS_CRATE" ]] || dep_exempt "$crate" "$dep"; then
            continue
        fi
        if [[ "$dep" =~ ^($CLIENT_CRATES)$ ]]; then
            echo "FAIL crates/$crate/Cargo.toml: depends on HTTP client \`$dep\`; outbound traffic goes through $EGRESS_CRATE" >&2
            failed=1
        elif [[ "$dep" =~ ^hyper(-util)?$ ]] && grep -qE "$CLIENT_FEATURES" <<<"$line"; then
            echo "FAIL crates/$crate/Cargo.toml: enables $dep's client; outbound traffic goes through $EGRESS_CRATE" >&2
            failed=1
        fi
    done < <(grep -E "^[[:space:]]*(\[[^]]*dependencies\.)?($CLIENT_CRATES|hyper|hyper-util)([[:space:]]*=|\])" "$manifest" || true)

    # 2. Sources.
    if contains "$crate" "${SRC_EXEMPT_CRATES[@]}" || [[ ! -d "${dir}src" ]]; then
        continue
    fi
    while IFS= read -r -d '' file; do
        files=$((files + 1))
        rel="${file#"$root"/}"
        allowed="$(src_allowed "$rel")"
        while IFS= read -r hit; do
            [[ -n "$hit" ]] || continue
            if [[ -n "$allowed" ]] && [[ "$hit" =~ ^($allowed)$ ]]; then
                continue
            fi
            echo "FAIL $rel: \`$hit\`; outbound traffic goes through $EGRESS_CRATE" >&2
            failed=1
        done < <(grep -vE '^[[:space:]]*//' "$file" | grep -oE "$SOURCE_PATTERNS" | sort -u || true)
    done < <(find "${dir}src" -name '*.rs' -type f -print0)
done

if ((files < 50)); then
    echo "FAIL scanned only $files source files; the walk is broken" >&2
    failed=1
fi
if ((failed != 0)); then
    exit 1
fi
echo "single egress path ok ($crates crates, $files source files)"
