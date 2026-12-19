# List the tasks.
default:
    @just --list

# Format every Rust crate.
fmt:
    cargo fmt --all

# Lint the workspace. Warnings are denied.
lint:
    cargo clippy --workspace --all-targets -- -D warnings

# Run workspace tests.
test:
    cargo test --workspace --all-targets

# Write the API's OpenAPI document and regenerate the TypeScript client types.
openapi:
    cargo run -q -p aftersight-api --example write_openapi
    cd packages/client-ts && npm run generate

# Check licenses, advisories, and banned crates (cargo-deny).
deny:
    cargo deny check

# Audit dependencies for known vulnerabilities (cargo-audit).
audit:
    cargo audit

# Build fuzz targets. Skips until `fuzz/Cargo.toml` exists.
fuzz-smoke:
    #!/usr/bin/env bash
    set -euo pipefail
    if [[ ! -f fuzz/Cargo.toml ]]; then
        echo "no fuzz targets yet (fuzz/Cargo.toml absent)"
        exit 0
    fi
    cargo fuzz build

# Start the desktop app. Skips until `apps/desktop` is scaffolded.
app-dev:
    #!/usr/bin/env bash
    set -euo pipefail
    if [[ ! -f apps/desktop/package.json ]]; then
        echo "apps/desktop is a placeholder; the Tauri app is not scaffolded yet"
        exit 0
    fi
    cd apps/desktop
    bun run dev

# Check formatting, lint, tests, crate headers, and dependency direction.
ci:
    cargo fmt --all -- --check
    cargo clippy --workspace --all-targets -- -D warnings
    cargo test --workspace --all-targets
    ./scripts/check-headers.sh
    python3 scripts/check_deps.py

# Typecheck and test the TypeScript client, and check its generated types are current.
client-ts:
    cd packages/client-ts && npm ci && npm run check

# CLI end-to-end suite against aftersightd --test-api. INSTA_UPDATE=always to rewrite snapshots.
cli-e2e:
    cargo test -p aftersight-daemon -p aftersight-cli --features aftersight-daemon/test-keystore --test cli_e2e

# Wall-clock budgets from docs/PERF_BUDGET.md. Run on a quiet machine; not a CI gate.
perf-budget:
    AFTERSIGHT_PERF_BUDGET=1 cargo test --profile eval -p aftersight-db --lib lifecycle_tests::insert_p99_during_a_hundred_thousand_row_retention -- --nocapture

# Testing prompt 14 item 6: Phase 0 capture budgets under full ML load (needs eval models).
# Hold the load and run perf-budget in a second shell once it prints "ml-load: ready".
ml-load hold="0":
    AFTERSIGHT_ML_LOAD_HOLD_SECS={{hold}} cargo test --profile eval -p aftersight-daemon --lib ml_load_tests -- --ignored --nocapture

# Supply-chain audits: every crate audited, imported, or exempted (supply-chain/).
vet:
    cargo vet --locked

# Release gates that run without secrets: versions, deny/audit/vet on both workspaces.
release-check version="0.1.0":
    scripts/release/check-version.sh {{version}}
    cargo deny check
    cargo deny --manifest-path apps/desktop/src-tauri/Cargo.toml check
    cargo audit
    cargo audit --file apps/desktop/src-tauri/Cargo.lock
    cargo vet --locked

# CycloneDX SBOMs for the daemon, CLI, desktop, and frontend into DIR.
sbom dir="target/sbom":
    scripts/release/sbom.sh {{dir}}

# 60-minute scripted workload against the running daemon (takes over the screen).
bench-phase0 *args:
    scripts/bench/phase0.sh {{args}}

# 60-minute Phase 1 workload (meetings, podcast, chat, index backfill). Takes over the screen and plays audio.
bench-phase1 *args:
    scripts/bench/phase1.sh {{args}}

# Put 25 fake secrets on screen and look for them everywhere (takes over the screen).
canary *args:
    scripts/security/canary.sh {{args}}

# Speak 20 fake secrets and look for them in transcripts, exports, chat, and the database.
canary-audio *args:
    scripts/security/canary-audio.sh {{args}}

# Review daemon and app logs for captured content.
log-review *args:
    python3 scripts/security/log_review.py {{args}}

# Unit tests for the bench report and the canary scanner.
scripts-test:
    python3 -m unittest scripts/bench/test_phase0_report.py scripts/bench/test_phase1_report.py scripts/security/test_canary_scan.py scripts/test_check_deps.py

# The suites are empty until those crates gain behaviour; this runs whatever
# tests named `evals` exist.
# Phase 1 evals: transcription, embeddings, local LLM.
evals:
    @echo "Phase 1 eval suites are empty in the skeleton; running any tests named 'evals'."
    cargo test --release -p aftersight-audio -p aftersight-embed -p aftersight-llm -- evals

# Offline only. No manifest exists yet, so this runs the crate's tests.
# Verify local model files against the pinned manifest (aftersight-models).
models-verify:
    @echo "No model manifest yet; running aftersight-models tests."
    cargo test -p aftersight-models

# Isolated data root ~/.aftersight-dev (not under ~/Documents, which the
# daemon refuses, and short enough for the socket path). Screen capture is
# off. Like any normal daemon run it creates the com.aftersight.master
# Keychain item. The mock audio source does not exist yet; until it lands
# this starts the daemon with audio off.
# Run the daemon for audio development (mock audio once it exists).
audio-dev:
    @echo "Mock audio is not implemented yet: starting the daemon with audio and capture off."
    mkdir -p "$HOME/.aftersight-dev" && chmod 700 "$HOME/.aftersight-dev"
    AFTERSIGHT_CAPTURE_ENABLED=false cargo run -p aftersight-daemon -- --data-root "$HOME/.aftersight-dev"
