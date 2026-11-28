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
