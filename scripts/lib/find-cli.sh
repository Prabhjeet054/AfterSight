# Resolve the aftersight CLI when it is not on PATH.
#
# Order: AFTERSIGHT_CLI, then PATH, then CARGO_TARGET_DIR when that variable
# is set, then the repo target directory, then the usual install locations.
# The chosen directory is prepended to PATH so later commands in the same
# script find the same binary.
#
# Prints the path, or the bare name `aftersight` when nothing was found so
# the caller's `command -v` check still fails closed.
#
# Usage: aftersight_use_cli "$ROOT"
# Sets CLI and prepends its directory to PATH in the current shell.
# `CLI="$(aftersight_find_cli "$ROOT")"` finds the binary but cannot change
# the caller's PATH, because command substitution runs in a subshell.

aftersight_find_cli() {
  local root="$1"
  local candidate dir
  local -a candidates=()

  if [[ -n "${AFTERSIGHT_CLI:-}" ]]; then
    candidate="$AFTERSIGHT_CLI"
  elif candidate="$(command -v aftersight 2>/dev/null)"; then
    :
  else
    candidate=""
    if [[ -n "${CARGO_TARGET_DIR:-}" ]]; then
      candidates+=("$CARGO_TARGET_DIR/release/aftersight" "$CARGO_TARGET_DIR/debug/aftersight")
    fi
    candidates+=(
      "$root/target/release/aftersight"
      "$root/target/debug/aftersight"
      "$HOME/.cargo/bin/aftersight"
      "$HOME/.local/bin/aftersight"
    )
    for candidate in "${candidates[@]}"; do
      if [[ -x "$candidate" ]]; then
        break
      fi
      candidate=""
    done
  fi

  if [[ -z "$candidate" ]]; then
    printf '%s\n' aftersight
    return 0
  fi

  # A relative AFTERSIGHT_CLI still has to become an absolute path before it
  # is put on PATH.
  if [[ "$candidate" != /* ]]; then
    candidate="$(cd "$(dirname "$candidate")" && pwd)/$(basename "$candidate")"
  fi
  dir="$(dirname "$candidate")"
  case ":$PATH:" in
    *":$dir:"*) ;;
    *) PATH="$dir:$PATH" ;;
  esac
  export PATH
  printf '%s\n' "$candidate"
}

# Resolve the CLI and put its directory on PATH in this shell.
aftersight_use_cli() {
  CLI="$(aftersight_find_cli "$1")"
  local dir
  if [[ "$CLI" == /* && -x "$CLI" ]]; then
    dir="$(dirname "$CLI")"
    case ":$PATH:" in
      *":$dir:"*) ;;
      *) PATH="$dir:$PATH" ;;
    esac
    export PATH
  fi
}
