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

# Check formatting, lint, tests, and crate headers.
ci:
    cargo fmt --all -- --check
    cargo clippy --workspace --all-targets -- -D warnings
    cargo test --workspace --all-targets
    ./scripts/check-headers.sh

# Typecheck and test the TypeScript client, and check its generated types are current.
client-ts:
    cd packages/client-ts && npm ci && npm run check

# CLI end-to-end suite against aftersightd --test-api. INSTA_UPDATE=always to rewrite snapshots.
cli-e2e:
    cargo test -p aftersight-daemon -p aftersight-cli --features aftersight-daemon/test-keystore --test cli_e2e

# Wall-clock budgets from docs/PERF_BUDGET.md. Run on a quiet machine; not a CI gate.
perf-budget:
    AFTERSIGHT_PERF_BUDGET=1 cargo test --release -p aftersight-db --lib lifecycle_tests::insert_p99_during_a_hundred_thousand_row_retention -- --nocapture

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

# Put 25 fake secrets on screen and look for them everywhere (takes over the screen).
canary *args:
    scripts/security/canary.sh {{args}}

# Review daemon and app logs for captured content.
log-review *args:
    python3 scripts/security/log_review.py {{args}}

# Unit tests for the bench report and the canary scanner.
scripts-test:
    python3 -m unittest scripts/bench/test_phase0_report.py scripts/security/test_canary_scan.py
