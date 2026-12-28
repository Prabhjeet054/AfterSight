#!/usr/bin/env bash
# Phase 2 S21 / P2-13 / TP2-13 / P2-14: the local-only daemon carries no cloud provider code.
# Fails if any provider endpoint, header or request-format string is in the
# built binary. Run after
#   cargo build -p aftersight-daemon --no-default-features --features local-only
set -euo pipefail

bin="${1:-target/debug/aftersightd}"
if [[ ! -f "$bin" ]]; then
  echo "no binary at $bin" >&2
  exit 1
fi

# Strings only the cloud provider modules contain.
needles=(
  "api.anthropic.com"
  "anthropic-version"
  "api.openai.com"
  "openai-responses"
  "openai-chat-completions"
  "anthropic-messages"
  "Cloud request notes:"
  # P2-14: the speech-to-text clients.
  "api.deepgram.com"
  "audio/transcriptions"
  "mip_opt_out"
)

found=0
for needle in "${needles[@]}"; do
  if LC_ALL=C grep -aqF -- "$needle" "$bin"; then
    echo "local-only binary contains \"$needle\"" >&2
    found=1
  fi
done
if [[ $found -ne 0 ]]; then
  exit 1
fi
echo "local-only binary: no cloud provider strings"

# TP2-13 item 7: no provider symbol either. Demangled names of the cloud
# provider modules and types (the debug build keeps its symbol table).
symbols="$(nm -C "$bin" 2>/dev/null || true)"
if [[ -z "$symbols" ]]; then
  echo "nm found no symbols in $bin (stripped?)" >&2
  exit 1
fi
pattern='aftersight_audio::cloud::engine|aftersight_audio::cloud::openai|aftersight_audio::cloud::deepgram|CloudSttEngine|aftersight_daemon::cloud_stt::|aftersight_llm::cloud::|aftersight_llm::ask::cloud::|AnthropicProvider|OpenAiProvider|OpenAiCompatProvider|CloudChat|aftersight_daemon::cloud_chat::'
hits="$(printf '%s\n' "$symbols" | LC_ALL=C grep -E -- "$pattern" || true)"
if [[ -n "$hits" ]]; then
  echo "local-only binary has cloud provider symbols:" >&2
  printf '%s\n' "$hits" | head -20 >&2
  exit 1
fi
echo "local-only binary: no cloud provider symbols ($(printf '%s\n' "$symbols" | wc -l | tr -d ' ') symbols scanned)"
