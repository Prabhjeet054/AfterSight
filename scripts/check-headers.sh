#!/usr/bin/env bash
# Fail when a crate root is missing its //! header, or when a crate other than
# aftersight-crypto / aftersight-capture-macos is missing #![forbid(unsafe_code)].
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

        case "$crate" in
            aftersight-crypto | aftersight-capture-macos) ;;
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
