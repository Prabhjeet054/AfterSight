#!/usr/bin/env bash
# Fail when a crate root is missing its //! header, or when a crate breaks its
# unsafe-code rule:
#   every crate not listed below      #![forbid(unsafe_code)] at the root
#   aftersight-crypto                 #![deny(unsafe_code)]; #[allow] only on chosen modules
#   aftersight-capture-macos,         #![deny(unsafe_op_in_unsafe_fn)] and
#   aftersight-audio-macos              #![cfg_attr(not(target_os = "macos"), forbid(unsafe_code))]
#   aftersight-audio                  #![deny(unsafe_code)] at the root; unsafe only in
#                                       src/ffi.rs, which has #![deny(unsafe_op_in_unsafe_fn)];
#                                       every other `mod` in lib.rs has #[forbid(unsafe_code)]
#   aftersight-db                     #![deny(unsafe_code)] and
#                                       #![deny(clippy::undocumented_unsafe_blocks)] at the root;
#                                       allow(unsafe_code) appears only in src/vec_ext.rs
#                                       (sqlite-vec registration, ADR 0024)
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
