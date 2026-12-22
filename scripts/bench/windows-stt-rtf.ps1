# STT real-time factor per backend on Windows (P2-07 testing, item 9).
#
# Builds stt_eval once per backend (each into its own target directory, so the
# builds do not overwrite each other) and runs evals/stt/evaluate.py with it.
# Prints one table row per backend for PERF_BUDGET.md "Windows inference
# backends" and writes evals/stt/.cache/results-<backend>.json.
#
#   pwsh scripts/bench/windows-stt-rtf.ps1                       # cpu, vulkan, cuda
#   pwsh scripts/bench/windows-stt-rtf.ps1 -Backends cpu,vulkan
#   pwsh scripts/bench/windows-stt-rtf.ps1 -Model whisper-small -Backends cpu
#
# Before the first run:
#   - models: python -I evals/stt/fetch_models.py whisper-small
#   - clips: evals/stt/fixtures.py needs macOS (afconvert, say). Run it on a
#     Mac and copy evals/stt/.cache/fixtures/ to the same path here.
#   - vulkan: the Vulkan SDK (glslc on PATH). cuda: the CUDA toolkit.
#
# "cpu" is the default build; Whisper also runs with --cpu there, so the row
# is CPU even on a machine with a GPU. A GPU build on a machine without that
# GPU falls back to the CPU: its row then says CPU (the report's "gpu" field).

param(
    [string[]]$Backends = @("cpu", "vulkan", "cuda"),
    [string]$Model = "whisper-small"
)

$ErrorActionPreference = "Stop"
$root = Resolve-Path (Join-Path $PSScriptRoot "..\..")
Set-Location $root

$python = if (Get-Command python -ErrorAction SilentlyContinue) { "python" } else { "py" }
$machine = (Get-CimInstance Win32_Processor | Select-Object -First 1).Name.Trim()
$gpus = (Get-CimInstance Win32_VideoController | ForEach-Object { "$($_.Name) ($($_.DriverVersion))" }) -join "; "
$build = (Get-ItemProperty "HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion").CurrentBuildNumber
Write-Host "CPU: $machine"
Write-Host "GPU: $gpus"
Write-Host "Windows build: $build"

$rows = @()
foreach ($backend in $Backends) {
    $target = Join-Path $root "target\stt-rtf-$backend"
    $features = @()
    if ($backend -ne "cpu") { $features = @("--features", $backend) }
    Write-Host "`n== $backend: building stt_eval =="
    $env:CARGO_TARGET_DIR = $target
    & cargo build --profile eval -p aftersight-audio --example stt_eval @features
    if ($LASTEXITCODE -ne 0) {
        Write-Warning "$backend build failed (is its SDK installed?); skipped"
        $rows += "| STT, ``$Model`` | $backend | ``$backend`` | under 0.5 | build failed |"
        continue
    }
    $env:AFTERSIGHT_STT_EVAL = Join-Path $target "eval\examples\stt_eval.exe"
    $env:AFTERSIGHT_STT_BACKEND = switch ($backend) { "cpu" { "CPU" } "vulkan" { "Vulkan" } "cuda" { "CUDA" } default { $backend } }
    $cpuFlag = @()
    if ($backend -eq "cpu") { $cpuFlag = @("--cpu") }
    Write-Host "== $backend: evaluating $Model =="
    & $python -I evals/stt/evaluate.py @cpuFlag $Model
    if ($LASTEXITCODE -ne 0) { throw "evaluate.py failed for $backend" }
    $suffix = $env:AFTERSIGHT_STT_BACKEND.ToLower()
    $result = Get-Content "evals/stt/.cache/results-$suffix.json" | ConvertFrom-Json | Select-Object -First 1
    $rtf = "{0:N3}" -f $result.rtf
    $ran = $result.backend
    $verdict = if ($result.rtf -lt 0.5) { "within 0.5" } else { "OVER 0.5: record the deviation in ADR 0044 (As built, P2-07)" }
    $rows += "| STT, ``$Model`` | $ran | ``$backend`` | under 0.5 | $rtf ($verdict) |"
}
Remove-Item Env:CARGO_TARGET_DIR, Env:AFTERSIGHT_STT_EVAL, Env:AFTERSIGHT_STT_BACKEND -ErrorAction SilentlyContinue

Write-Host "`nRows for docs/PERF_BUDGET.md (Windows inference backends); add the CPU, GPU and build above:"
$rows | ForEach-Object { Write-Host $_ }
