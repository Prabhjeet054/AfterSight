# ADR 0046: One egress broker for every outbound connection

## Status

Accepted (Phase 2 design, Prompt 02). Plan number: "ADR 0024". Implemented by P2-01 (crate scaffold and `scripts/ci/single-egress.sh`), P2-11 (broker, Offline mode, ledger, kill switch; models and updater moved onto it), P2-12 (payload types and approvals) and P2-25 (daemon wiring and health).

## Context

Phase 1 had one outbound path: model downloads in `aftersight-models` ([ADR 0025](0025-model-supply-chain.md)), plus the user-started update check. Phase 2 adds cloud LLMs, cloud STT and lens network access, each a way for captured content to leave the machine. If each feature carried its own HTTP client, every one would need its own allowlist, proxy handling, TLS policy, logging and review, and one forgotten client (or a dependency that phones home) would be invisible. Environment proxy variables (`HTTPS_PROXY`, `ALL_PROXY`) are read by most HTTP clients by default and can silently route traffic through a third party.

## Decision

1. **`aftersight-egress` is the only crate that may depend on an HTTP client or open an outbound socket.** `scripts/ci/single-egress.sh` fails CI otherwise. Exempt by path: the API listener and the API's own Unix-socket client, the loopback-only Ollama client (Ollama never goes through the broker; [ADR 0027](0027-local-llm-via-ollama.md)), and the test-only model host. `aftersight-models` is exempt only until P2-11 moves it onto the broker.
2. **One request shape.** `EgressBroker::request(EgressRequest { purpose, method, url, headers, body: OutboundBody, data_classes, approval: ApprovalToken })`.
   - `Purpose`: `ModelDownload`, `UpdateCheck`, `CloudLlm{provider_id}`, `CloudStt{provider_id}`, `Lens{lens_id}`, each with its own host allowlist (manifest hosts; the updater host; the provider's configured base host; the lens's declared and granted hosts).
   - `OutboundBody` is constructible only by the outbound pipeline ([ADR 0047](0047-redact-first-cloud.md)) or as `NoUserContent(bytes)` for model downloads and update checks, through a crate-private constructor. Captured content cannot reach a request any other way; a trybuild compile-fail test proves it.
   - `ApprovalToken` is minted only by the preview flow or a standing grant, is single-use, and is bound to the payload hash.
3. **Offline mode is on by default.** With it on, every purpose except a user-started `ModelDownload` or `UpdateCheck` is refused with `EgressError::Offline`. Turning it off is an admin action, audited and shown in the tray. Settings can turn it on from the environment, never off.
4. **Transport policy:** rustls, TLS 1.2+, webpki roots plus OS roots (rustls-platform-verifier); no redirects to another host; connect timeout 5 s and a total timeout and response-size cap per purpose; proxies **only** from `settings.egress.proxy` (credentials in the secrets store), with environment proxy lookup explicitly disabled; DNS answers in loopback, private (RFC 1918, ULA) or link-local ranges are refused for every purpose.
5. **Ledger:** every request, allowed or refused, appends an `egress_ledger` row through the DB writer: purpose, host, bytes out and in, data classes, redaction and pseudonym counts, SHA-256 of the exact bytes sent, approval kind, outcome. Rows are HMAC-chained with the audit key. **The payload itself is never stored.**
6. **Kill switch:** `panic_stop()` (tray: "Stop all network activity") cancels in-flight requests within 1 s, turns Offline mode on, and needs admin to reverse.
7. Per-purpose rate limits and a global bytes-per-hour ceiling as a backstop.

## Consequences

- One place to review for "what can leave", one place for TLS and proxy policy, one ledger the user can read.
- Model downloads and the updater change transport (P2-11) with no behaviour change: same hosts, same hash checks.
- Ollama stays outside the broker because it is loopback-only and the broker refuses loopback; its own network use (model pulls) is Ollama's, not ours.
- The source check is pattern-based. A dependency that opens sockets internally (for example via a C library) is caught only by review and by the runtime canary run (P2-30), not by the grep (T46).

## Alternatives

- **A shared HTTP client wrapper used by each crate.** Rejected: nothing stops a crate from adding its own client; the CI rule needs one owning crate.
- **An OS firewall rule (per-app).** Rejected as the mechanism: not portable, needs admin rights on Windows, and cannot see payloads or purposes. Users may add one as defence in depth.
- **Honouring `HTTPS_PROXY`.** Rejected: environment variables are set by many tools and would let any of them redirect our traffic.
- **Logging payloads in the ledger for auditability.** Rejected: the ledger would become a second copy of everything sent. The SHA-256 lets the user match a previewed payload instead.
