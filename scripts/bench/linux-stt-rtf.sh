#!/usr/bin/env bash
# STT real-time factor per backend on Linux (P2-10, item 5).
#
# Builds stt_eval once per backend (each into its own target directory, so
# the builds do not overwrite each other) and runs evals/stt/evaluate.py with
# it. Prints one table row per backend for docs/PERF_BUDGET.md "Linux
# inference backends" and writes evals/stt/.cache/results-<backend>.json.
#
#   scripts/bench/linux-stt-rtf.sh                         # cpu vulkan cuda onnx-cpu
#   scripts/bench/linux-stt-rtf.sh cpu vulkan
#   MODEL=whisper-small scripts/bench/linux-stt-rtf.sh cpu
#
# Backends:
#   cpu        whisper.cpp on the CPU (the default build, run with --cpu)
#   vulkan     whisper.cpp's Vulkan backend (--features vulkan): needs the
#              Vulkan headers, loader and glslc (Fedora: vulkan-headers
#              vulkan-loader-devel glslc); falls back to the CPU at run time
#              without a Vulkan device
#   cuda       whisper.cpp's CUDA backend (--features cuda): needs the CUDA
#              toolkit (nvcc); x86_64 with an NVIDIA driver
#   onnx-cpu   Parakeet on ONNX Runtime's CPU provider (the default)
#   onnx-cuda  Parakeet on ONNX Runtime's CUDA provider (--features onnx-cuda,
#              off by default): pyke ships it for x86_64 only
#
# Before the first run:
#   - models: python3 -I evals/stt/fetch_models.py whisper-small parakeet-tdt-0.6b-v3
#   - clips: evals/stt/fixtures.py needs macOS (afconvert, say). Run it on a
#     Mac and copy evals/stt/.cache/fixtures/ to the same path here.
#
# A GPU build on a machine without that GPU falls back to the CPU: its row
# then says CPU (the report's "gpu" field). In a VM, Vulkan runs on llvmpipe
# (lavapipe), a CPU implementation: that row measures the build and the
# fallback path, not a GPU.
set -euo pipefail

root="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$root"
model="${MODEL:-whisper-small}"
parakeet="${PARAKEET:-parakeet-tdt-0.6b-v3}"
if [ "$#" -gt 0 ]; then backends=("$@"); else backends=(cpu vulkan cuda onnx-cpu); fi

echo "CPU: $(grep -m1 -E 'model name|^Model' /proc/cpuinfo | cut -d: -f2- | sed 's/^ *//') ($(nproc) threads, $(uname -m))"
if command -v vulkaninfo >/dev/null 2>&1; then
    echo "Vulkan: $(vulkaninfo --summary 2>/dev/null | grep -m1 deviceName | cut -d= -f2- | sed 's/^ *//')"
fi
if command -v nvidia-smi >/dev/null 2>&1; then
    echo "NVIDIA: $(nvidia-smi --query-gpu=name,driver_version --format=csv,noheader | head -1)"
fi
echo "Kernel: $(uname -r)"

rows=()
for backend in "${backends[@]}"; do
    target="$root/target/stt-rtf-$backend"
    features=()
    cpu_flag=()
    eval_model="$model"
    case "$backend" in
        cpu) cpu_flag=(--cpu); label=CPU ;;
        vulkan) features=(--features vulkan); label=Vulkan ;;
        cuda) features=(--features cuda); label=CUDA ;;
        onnx-cpu) eval_model="$parakeet"; label=ONNX-CPU ;;
        onnx-cuda) features=(--features onnx-cuda); eval_model="$parakeet"; label=ONNX-CUDA ;;
        *) echo "unknown backend $backend" >&2; exit 2 ;;
    esac
    echo
    echo "== $backend: building stt_eval =="
    if ! CARGO_TARGET_DIR="$target" cargo build --profile eval -p aftersight-audio --example stt_eval "${features[@]}"; then
        echo "warning: $backend build failed (is its SDK installed?); skipped" >&2
        rows+=("| STT, \`$eval_model\` | $label | \`$backend\` | under 0.5 | build failed |")
        continue
    fi
    echo "== $backend: evaluating $eval_model =="
    AFTERSIGHT_STT_EVAL="$target/eval/examples/stt_eval" AFTERSIGHT_STT_BACKEND="$label" \
        python3 -I evals/stt/evaluate.py "${cpu_flag[@]}" "$eval_model"
    suffix="$(echo "$label" | tr '[:upper:]' '[:lower:]')"
    row="$(python3 -I - "evals/stt/.cache/results-$suffix.json" "$eval_model" "$backend" <<'PY'
import json, sys
path, model, backend = sys.argv[1:4]
result = json.load(open(path, encoding="utf-8"))[0]
rtf = result["rtf"]
verdict = "within 0.5" if rtf < 0.5 else "OVER 0.5: record the deviation in ADR 0045 (As built, P2-10)"
wer = result["librispeech_wer"] * 100
print(f"| STT, `{model}` | {result['backend']} | `{backend}` | under 0.5 | {rtf:.3f} ({verdict}); LibriSpeech WER {wer:.2f}% |")
PY
)"
    rows+=("$row")
done

echo
echo "Rows for docs/PERF_BUDGET.md (Linux inference backends); add the CPU and GPU above:"
printf '%s\n' "${rows[@]}"
