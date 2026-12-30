#!/usr/bin/env bash
# Fail when a crate root is missing its //! header, or when a crate breaks its
# unsafe-code rule:
#   every crate not listed below      #![forbid(unsafe_code)] at the root
#   aftersight-crypto                 #![deny(unsafe_code)]; #[allow] only on chosen modules
#   aftersight-capture-macos,         #![deny(unsafe_op_in_unsafe_fn)] and
#   aftersight-audio-macos              #![cfg_attr(not(target_os = "macos"), forbid(unsafe_code))]
#   aftersight-capture-windows,       #![deny(unsafe_op_in_unsafe_fn)] and
#   aftersight-audio-windows            #![cfg_attr(not(target_os = "windows"), forbid(unsafe_code))]
#   aftersight-capture-linux,         #![deny(unsafe_op_in_unsafe_fn)] and
#   aftersight-audio-linux              #![cfg_attr(not(target_os = "linux"), forbid(unsafe_code))]
#   aftersight-platform               #![deny(unsafe_code)] at the root; allow(unsafe_code) only on
#                                       the `macos`, `windows` and `linux` modules, each
#                                       cfg'd to its OS, and each file has
#                                       #![deny(unsafe_op_in_unsafe_fn)]
#   aftersight-audio                  #![deny(unsafe_code)] at the root; unsafe only in
#                                       src/ffi.rs, which has #![deny(unsafe_op_in_unsafe_fn)];
#                                       every other `mod` in lib.rs has #[forbid(unsafe_code)]
#   aftersight-fs                     #![deny(unsafe_code)] at the root; allow(unsafe_code) only on
#                                       the Windows `mod os` (src/win_util.rs: Win32 security
#                                       descriptors; aftersight-platform depends on this crate,
#                                       so it cannot use the platform layer), which is
#                                       cfg(windows); every other `mod` has #[forbid(unsafe_code)]
#   aftersight-db                     #![deny(unsafe_code)] and
#                                       #![deny(clippy::undocumented_unsafe_blocks)] at the root;
#                                       allow(unsafe_code) appears only in src/vec_ext.rs
#                                       (sqlite-vec registration, ADR 0024)
#   aftersight-lens                   #![deny(unsafe_code)] and
#                                       #![deny(clippy::undocumented_unsafe_blocks)] at the root;
#                                       allow(unsafe_code) appears once, in src/cache.rs
#                                       (Component::deserialize of an authenticated cache
#                                       entry, ADR 0050)
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
failed=0
checked=0

shopt -s nullglob
crate_dirs=("$root"/crates/*/)
if ((${#crate_dirs[@]} == 0)); then
    echo "no crates found under crates/" >&2
    exit 1
fi

for crate_dir in "${crate_dirs[@]}"; do
    crate="$(basename "$crate_dir")"
    sources=("$crate_dir"src/lib.rs "$crate_dir"src/main.rs)
    found_source=0

    for file in "${sources[@]}"; do
        if [[ ! -f "$file" ]]; then
            continue
        fi
        found_source=1
        checked=$((checked + 1))
        rel="${file#"$root"/}"

        if ! grep -q '^//!' "$file"; then
            echo "FAIL $rel: missing //! crate header" >&2
            failed=1
        fi

        require() { # <pattern> <message>
            if ! grep -q -- "$1" "$file"; then
                echo "FAIL $rel: $2" >&2
                failed=1
            fi
        }
        case "$crate" in
            aftersight-crypto)
                require '^#!\[deny(unsafe_code)\]' "missing #![deny(unsafe_code)]"
                ;;
            aftersight-capture-macos | aftersight-audio-macos)
                require '^#!\[deny(unsafe_op_in_unsafe_fn)\]' "missing #![deny(unsafe_op_in_unsafe_fn)]"
                require '^#!\[cfg_attr(not(target_os = "macos"), forbid(unsafe_code))\]' \
                    "missing the non-macOS #![cfg_attr(..., forbid(unsafe_code))]"
                ;;
            aftersight-capture-windows | aftersight-audio-windows | aftersight-capture-linux | aftersight-audio-linux)
                os="${crate##*-}"
                require '^#!\[deny(unsafe_op_in_unsafe_fn)\]' "missing #![deny(unsafe_op_in_unsafe_fn)]"
                require "^#!\\[cfg_attr(not(target_os = \"$os\"), forbid(unsafe_code))\\]" \
                    "missing the non-$os #![cfg_attr(..., forbid(unsafe_code))]"
                ;;
            aftersight-platform)
                require '^#!\[deny(unsafe_code)\]' "missing #![deny(unsafe_code)]"
                for os in macos windows linux; do
                    # `#[cfg(target_os = "<os>")]`, `#[allow(unsafe_code)]`, `mod <os>;`
                    if ! grep -A2 "^#\[cfg(target_os = \"$os\")\]\$" "$file" | grep -q "^mod $os;"; then
                        echo "FAIL $rel: mod $os must be declared under #[cfg(target_os = \"$os\")]" >&2
                        failed=1
                    fi
                    module="${crate_dir}src/$os.rs"
                    if [[ ! -f "$module" ]] || ! grep -q '^#!\[deny(unsafe_op_in_unsafe_fn)\]' "$module"; then
                        echo "FAIL ${module#"$root"/}: missing, or missing #![deny(unsafe_op_in_unsafe_fn)]" >&2
                        failed=1
                    fi
                done
                # allow(unsafe_code) only directly above `mod macos|windows|linux;`.
                bad="$(awk '
                    /allow\(unsafe_code\)/ { pending = NR; next }
                    pending && /^mod (macos|windows|linux);/ { pending = 0; next }
                    pending { print pending; pending = 0 }
                ' "$file")"
                others="$(grep -rl 'allow(unsafe_code)' "${crate_dir}src" | grep -v '/src/lib\.rs$' || true)"
                if [[ -n "$bad" || -n "$others" ]]; then
                    echo "FAIL $rel: allow(unsafe_code) outside the per-OS module declarations" >&2
                    failed=1
                fi
                ;;
            aftersight-fs)
                require '^#!\[deny(unsafe_code)\]' "missing #![deny(unsafe_code)]"
                require '^#!\[deny(unsafe_op_in_unsafe_fn, clippy::undocumented_unsafe_blocks)\]' \
                    "missing #![deny(unsafe_op_in_unsafe_fn, clippy::undocumented_unsafe_blocks)]"
                # The only allow is `#[cfg(windows)]`, `#[allow(unsafe_code)]`,
                # `#[path = "win_util.rs"]`, `mod os;`. Every other `mod` line
                # has #[forbid(unsafe_code)] among the attributes above it.
                if ! grep -A3 '^#\[cfg(windows)\]$' "$file" | grep -A2 '^#\[allow(unsafe_code)\]$' \
                    | grep -A1 '^#\[path = "win_util.rs"\]$' | grep -q '^mod os;$'; then
                    echo "FAIL $rel: the Windows mod os must be cfg(windows) + allow(unsafe_code) + win_util.rs" >&2
                    failed=1
                fi
                bad="$(awk '
                    /^#\[/ { attrs = attrs $0; next }
                    /^(pub )?mod / {
                        if (attrs !~ /forbid\(unsafe_code\)/ && !(attrs ~ /allow\(unsafe_code\)/ && attrs ~ /win_util\.rs/ && attrs ~ /cfg\(windows\)/)) print NR
                        attrs = ""; next
                    }
                    { attrs = "" }
                ' "$file")"
                if [[ "$(grep -c 'allow(unsafe_code)' "$file")" != 1 || -n "$bad" ]]; then
                    echo "FAIL $rel: a module without #[forbid(unsafe_code)] (lines: ${bad:-none}), or a second allow" >&2
                    failed=1
                fi
                others="$(grep -rl 'allow(unsafe_code)' "${crate_dir}src" | grep -v '/src/lib\.rs$' || true)"
                if [[ -n "$others" ]]; then
                    echo "FAIL $rel: allow(unsafe_code) outside lib.rs: $(echo ${others//"$root"\//})" >&2
                    failed=1
                fi
                ;;
            aftersight-db)
                require '^#!\[deny(unsafe_code)\]' "missing #![deny(unsafe_code)]"
                require '^#!\[deny(clippy::undocumented_unsafe_blocks)\]' \
                    "missing #![deny(clippy::undocumented_unsafe_blocks)]"
                others="$(grep -rl 'allow(unsafe_code)' "${crate_dir}src" | grep -v '/src/vec_ext\.rs$' || true)"
                if [[ -n "$others" ]]; then
                    echo "FAIL $rel: allow(unsafe_code) outside src/vec_ext.rs: $(echo ${others//"$root"\//})" >&2
                    failed=1
                fi
                ;;
            aftersight-lens)
                require '^#!\[deny(unsafe_code)\]' "missing #![deny(unsafe_code)]"
                require '^#!\[deny(clippy::undocumented_unsafe_blocks)\]' \
                    "missing #![deny(clippy::undocumented_unsafe_blocks)]"
                others="$(grep -rl 'allow(unsafe_code)' "${crate_dir}src" | grep -v '/src/cache\.rs$' || true)"
                if [[ -n "$others" ]]; then
                    echo "FAIL $rel: allow(unsafe_code) outside src/cache.rs: $(echo ${others//"$root"\//})" >&2
                    failed=1
                fi
                if [[ "$(grep -c 'allow(unsafe_code)' "${crate_dir}src/cache.rs")" != 1 ]]; then
                    echo "FAIL $rel: src/cache.rs must have exactly one allow(unsafe_code)" >&2
                    failed=1
                fi
                ;;
            aftersight-audio)
                require '^#!\[deny(unsafe_code)\]' "missing #![deny(unsafe_code)]"
                ffi="${crate_dir}src/ffi.rs"
                if [[ ! -f "$ffi" ]] || ! grep -q '^#!\[deny(unsafe_op_in_unsafe_fn)\]' "$ffi"; then
                    echo "FAIL ${ffi#"$root"/}: missing, or missing #![deny(unsafe_op_in_unsafe_fn)]" >&2
                    failed=1
                fi
                # Every module other than ffi must carry #[forbid(unsafe_code)] on the
                # line before its declaration.
                bad="$(awk '
                    /^[[:space:]]*(pub(\([^)]*\))?[[:space:]]+)?mod[[:space:]]+[a-z_0-9]+[[:space:]]*[;{]/ {
                        name = $0; sub(/.*mod[[:space:]]+/, "", name); sub(/[^a-z_0-9].*/, "", name)
                        if (name != "ffi" && prev !~ /#\[forbid\(unsafe_code\)\]/) print name
                    }
                    { if ($0 !~ /^[[:space:]]*#\[cfg/) prev = $0 }
                ' "$file")"
                if [[ -n "$bad" ]]; then
                    echo "FAIL $rel: modules without #[forbid(unsafe_code)]: $(echo $bad)" >&2
                    failed=1
                fi
                ;;
            *)
                if ! grep -q '^#!\[forbid(unsafe_code)\]' "$file"; then
                    echo "FAIL $rel: missing #![forbid(unsafe_code)]" >&2
                    failed=1
                fi
                ;;
        esac
    done

    if ((found_source == 0)); then
        echo "FAIL crates/$crate: missing src/lib.rs and src/main.rs" >&2
        failed=1
    fi
done

if ((failed != 0)); then
    exit 1
fi

echo "crate headers ok ($checked files)"
