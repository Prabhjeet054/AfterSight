# ADR 0055: A local-only build flavor with no cloud provider code

## Status

Accepted (Phase 2 design, Prompt 02). Plan number: "ADR 0033". Implemented by P2-01 (features and the mutual-exclusion `compile_error!`), P2-13 and P2-14 (providers behind `cloud-providers`), P2-30 (separate download, SBOM and CI symbol check).

## Context

Phase 2 adds cloud LLM and STT providers ([ADR 0047](0047-redact-first-cloud.md), [ADR 0049](0049-cloud-stt-per-meeting.md)). They are off by default and gated by Offline mode, preview and grants. Some users and organizations want a stronger promise: binaries that **cannot** talk to a cloud model, whatever the settings say. A setting cannot give that promise; code that is not compiled in can.

## Decision

1. `aftersight-llm` has two features: `cloud-providers` (default, the standard build) and `local-only`. Enabling both is `compile_error!("local-only and cloud-providers are mutually exclusive")`.
2. The daemon forwards them (`aftersight-daemon` features `cloud-providers` and `local-only`); `aftersight-api` depends on `aftersight-llm` without default features so the daemon alone picks the flavor. Build: `cargo build -p aftersight-daemon --no-default-features --features local-only` (`just local-only`).
3. All cloud provider code (LLM and STT) lives in modules compiled only with `cloud-providers`.
4. CI builds the local-only flavor on every PR and checks that both features together fail to compile (P2-01). P2-13 adds a symbol check (`nm` or `cargo bloat --crates`) proving no Anthropic or OpenAI provider symbols are present.
5. P2-30 ships it as a separate download with its own SBOM. Its settings UI has no cloud section.
6. The egress broker stays in the local-only flavor: model downloads and update checks still need it, and lenses may still be granted egress to their own hosts. "Local-only" means no cloud model providers, not "no network".

## Consequences

- A verifiable answer to "can this build send my data to an AI provider?": no, the code is absent.
- Two flavors to build, sign and test. The release pipeline grows accordingly.
- Users who want no network at all keep Offline mode on, and can skip lenses with egress capabilities.

## Alternatives

- **A setting or policy that disables providers.** Rejected as the only control: settings can be changed by anyone with the user's session, and a bug can ignore them.
- **Local-only as the only build.** Rejected: users who want cloud answers would turn to MCP clients that send everything without our redaction.
- **A runtime flag baked at build time (`const`).** Rejected: the provider code would still be in the binary; dead-code elimination is not a guarantee.
