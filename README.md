# Aftersight

Aftersight is a local-first, private-by-construction memory of what you have seen on your computer. It records the screen when something meaningful changes, scrubs secrets before anything is stored, encrypts the result, and makes that history searchable by you and by AI agents on the same machine. What it records is more sensitive than a password manager: the screen can show typed passwords, 2FA codes, bank pages, health portals, and private messages.

## Phase 0 scope

Phase 0 is a single-user macOS application. It delivers event-driven screen capture (accessibility-tree text first, Apple Vision OCR as fallback), inline secret scrubbing, encryption at rest (SQLCipher for the database, XChaCha20-Poly1305 for screenshots, keys in the macOS Keychain), FTS5 search, an authenticated local API, a CLI, an MCP server, and a Tauri desktop app.

Audio, semantic search, Windows and Linux capture, a plugin runtime, and sync are later phases. The Phase 0 crates leave traits and key classes for those seams.

## Phase 1 scope

Phase 1 builds on Phase 0 without changing its behaviour. It adds, all on-device:

- **Audio transcription** (`aftersight-audio`, `aftersight-audio-macos`): microphone and system audio turned into scrubbed transcript text with a local model. **Audio is off by default.** It starts only after you turn it on and grant the permission, follows the same pause, lock, and exclusion rules as screen capture, and stores transcript text, not raw audio.
- **Semantic search** (`aftersight-embed`): local embeddings of scrubbed text next to the existing full-text search.
- **Local language model** (`aftersight-llm`): summaries and questions over your own history, run on this Mac. Cloud model providers are not allowed in Phase 1; the `cloud-providers` feature does not compile.
- **Model management** (`aftersight-models`): a pinned manifest and offline hash checks for model files.
- **A resource governor** (`aftersight-governor`): background work backs off on CPU, memory, battery, and heat so capture stays inside the Phase 0 performance budget.

These crates are skeletons for now: headers and safety attributes, no behaviour.

**No captured data ever leaves the device**, in Phase 1 as in Phase 0: no screen frames, text, audio, transcripts, embeddings, or model prompts are uploaded. The only network request the product makes is the update check you start yourself.

The Cargo workspace at the repository root holds eighteen crates under `crates/` (twelve from Phase 0, six Phase 1 skeletons). `apps/desktop` is the Tauri desktop app, which bundles the daemon. `packages/client-ts` is the TypeScript client of the local API, generated from its OpenAPI document; `just openapi` regenerates both.

## Connect an AI assistant (MCP)

```sh
claude mcp add aftersight -- aftersight mcp
```

For Cursor, add `{"mcpServers":{"aftersight":{"command":"aftersight","args":["mcp"]}}}` to `~/.cursor/mcp.json`. The server is read-only and marks screen text as untrusted. See [docs/CLI.md](docs/CLI.md#mcp-server).

## Build

Install the stable toolchain pinned in `rust-toolchain.toml` (Rust 1.100.0, with `rustfmt` and `clippy`). From the repository root:

```bash
cargo build --workspace
```

That produces the `aftersightd` daemon and the `aftersight` CLI. The CLI's commands, `--json` output, and exit codes are in [docs/CLI.md](docs/CLI.md). The desktop app is built from `apps/desktop`; see `apps/desktop/README.md`.

## Test

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --all-targets
```

The `justfile` wraps the same checks: `just fmt`, `just lint`, `just test`, and `just ci`. It also defines `just deny`, `just audit`, `just fuzz-smoke`, and `just app-dev` for the gates added with CI and the app.

## License

[Apache License 2.0](LICENSE), as a placeholder decision. See [docs/adr/0001-license.md](docs/adr/0001-license.md). Implementation is clean-room: do not copy code from source-available projects such as screenpipe.

## Early testers

Version 0.1.0 is for early testers: install, permissions, updates, deleting your data, and private vulnerability reporting are in [docs/TESTERS.md](docs/TESTERS.md). Changes are in [CHANGELOG.md](CHANGELOG.md); how releases are built and signed is in [docs/RELEASING.md](docs/RELEASING.md).

## Security

Captured data never leaves the device in Phase 0; the only network request is the update check you start yourself. Report vulnerabilities privately through [GitHub Security Advisories](https://github.com/Prabhjeet054/AfterSight/security/advisories/new); details, supported versions, and key handling are in [docs/SECURITY.md](docs/SECURITY.md). The Phase 0 security review is [docs/SECURITY_REVIEW_PHASE0.md](docs/SECURITY_REVIEW_PHASE0.md).
