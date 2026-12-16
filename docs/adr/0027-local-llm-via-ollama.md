# ADR 0027: Local chat model through Ollama on loopback only

## Status

Accepted (Phase 1). Plan number: "ADR 0017". Prompt 19 records the Ollama version and API shapes it was tested against.

## Context

"Ask your history" needs a capable instruct model (7–8B parameters for good answers) running on the user's Mac. Options are to embed a runtime (llama.cpp via bindings, MLX) in the daemon, or to talk to a separately installed runtime. Running an 8B model inside `aftersightd` would put gigabytes of weights, a large native parser, and Metal GPU work in the process that holds the encryption keys and does capture. Ollama is widely installed, manages model downloads and quantizations, exposes an HTTP API, and keeps the model in its own process.

Ollama's HTTP API has **no authentication**. Anything on the machine that can reach its port can send prompts, read responses, pull or delete models. And the port (11434 by default) can be bound by any process if Ollama is not running.

## Decision

1. `LlmProvider` trait with one implementation, `OllamaProvider`. The trait has no tool calling: the chat model cannot act; it reads retrieved context and writes text with citations.
2. Loopback only. `llm.ollama_url` must be `127.0.0.1`, `::1`, or literal `localhost`; any other host fails settings validation, and env cannot change it. The address is resolved once and the socket address pinned. Redirects are refused. Proxy environment variables are ignored.
3. Model pinning. The user selects a model; its digest is stored. Each request checks the digest (cached 5 minutes); a change refuses the request with "model changed, re-confirm in settings".
4. Fake-Ollama check. Before use, the daemon identifies the process listening on the port (libproc), and requires its executable to be at a known Ollama install path with a valid code signature from Ollama's team id. Otherwise it refuses and explains. This raises the bar; it is not a security boundary against same-user malware.
5. No content logging by us. Prompts, retrieved context, and outputs are never logged at any level in release builds. Ollama's own logging (server log at `~/.ollama/logs/server.log`, verbosity under `OLLAMA_DEBUG`) is documented in [PRIVACY.md](../PRIVACY.md#chat-runs-only-on-your-mac) so users know what Ollama itself may write.
6. Timeouts: connect 2 s, first token 30 s, idle 15 s; total answer budget 60 s. Chat acquires a governor permit (`WorkClass::Llm`) so background ML yields.
7. Retrieved content is wrapped as untrusted data (`untrusted_screen_content`, `untrusted_audio_transcript`), escaped, NFKC-normalized, with zero-width and bidi controls stripped. Citations are validated; links and images in answers render as plain text; answers are scrubbed again.
8. `llm.enabled` defaults to `false`; no model is chosen by default.

## Consequences

- Keys, capture, and the model runtime are in different processes. A crafted model file exploits Ollama, not `aftersightd`.
- Any local process can talk to Ollama directly, and can therefore read prompts and answers in flight only if it can observe the connection or Ollama's logs; it can always run its own prompts. Aftersight cannot add authentication to Ollama. Residual risk is in threat T40.
- Users must install Ollama separately. The model manager shows detected models and links to Ollama's site.
- Ollama API changes can break the client; the tested version is recorded here and in the doctor check.

## Alternatives

- Embed llama.cpp in the daemon. Rejected: puts a large native parser and multi-GB weights into the key-holding process; blows the daemon's memory budget.
- Embed llama.cpp in a separate helper process we ship and sign. Strong option for Phase 2: we would control authentication (UDS + peer check) and model pinning. Deferred to limit Phase 1 scope.
- LM Studio / llama-server / any OpenAI-compatible local server. Not in Phase 1; same loopback rules would apply. One provider keeps the attack surface small.
- MLX. Apple-only, Python-centric runtime; no Phase 2 path.

## Implementation (Prompt 19)

**Tested against.** Ollama 0.40.21 (macOS, `Ollama.app`), checked against the official API reference (`docs/api.md` in the ollama repository) on 2026-12-16, when the latest release was 0.40.22. The doctor check (Prompt 26) reports a running version different from this one.

**Endpoints and shapes used.** Nothing else is called.

| Call | Used for | Fields read |
|---|---|---|
| `GET /api/tags` | model list; the digest check | `models[].name`, `.digest` (64 hex), `.size`, `.details.family`, `.parameter_size`, `.quantization_level` |
| `POST /api/show` `{"model"}` | context length | `model_info["general.architecture"]`, `model_info["<arch>.context_length"]`, `details.family`. It has no digest, so the digest comes from `/api/tags`. |
| `POST /api/chat` `{"model", "messages":[{"role","content"}], "stream":true, "options":{"temperature","num_predict","stop"}}` | the answer | NDJSON lines: `message.content` becomes a token; `done`, `done_reason` (`stop`/`length`), `eval_count` end the stream; `error` ends it with `LlmError::Server` (the text is dropped). `message.thinking` is ignored. No `tools` field is ever sent. `"think": false` is always sent: with thinking on, a reasoning model such as qwen3 puts its reasoning in `message.thinking`, which is never shown, and can use the whole `num_predict` budget before it answers (seen in testing: qwen3:1.7B returned no content for "Say hello" with 32 tokens). Models without thinking accept the field. |

Unknown fields are ignored. A line over 1 MiB, invalid JSON, or a metadata body over 8 MiB is a protocol error.

**Transport.** The crate does not use a general HTTP client. Each call opens one `TcpStream` to the pinned `SocketAddr` and runs a hyper HTTP/1 handshake on it. There is no pool, no resolver, no proxy code and no redirect logic: proxy environment variables cannot apply because nothing reads them, and any 3xx is `LlmError::Redirect`. `Endpoint::parse` accepts only `http://127.0.0.1:port`, `http://[::1]:port` and `http://localhost:port`. `localhost` maps to `127.0.0.1` without a DNS lookup. Any other host, a path, user info, a query or `https` is refused. The `Host` header is the pinned address.

**Model pinning.** `llm.model` plus `llm.model_digest` (new; 64 lowercase hex) are the pin. With chat enabled and a model chosen, the digest is required (AS-CONFIG-056). Changing either is a privacy-weakening change in the settings audit. Before each answer, `/api/tags` is read unless a check passed within 5 minutes. A different digest, or a missing model, refuses the request before the prompt is sent.

**Fake-Ollama check.** `OllamaProcessCheck` runs before every call, including metadata calls. The process lookup is the `aftersight_core::PortOwnerProbe` trait. Its macOS implementation is `MacPortOwnerProbe` in `aftersight-capture-macos`, the crate that already holds the reviewed macOS FFI; the daemon injects it, and `aftersight-llm` stays `forbid(unsafe_code)`. The probe:

1. lists this user's processes (`proc_listallpids`);
2. finds TCP sockets in `LISTEN` state on the port, bound to the address or a wildcard (`proc_pidinfo(PROC_PIDLISTFDS)` and `proc_pidfdinfo(PROC_PIDFDSOCKETINFO)`);
3. reads each process's executable (`proc_pidpath`);
4. checks the *running* code (`SecCodeCopyGuestWithAttributes` by pid, then `SecCodeCheckValidity`) against Apple's Developer ID chain, `anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] exists and certificate leaf[field.1.2.840.113635.100.6.1.13] exists`;
5. only when that passes, reads the team and identifier (`SecCodeCopySigningInformation`).

The check then requires exactly one listener. Its canonical path must be `/Applications/Ollama.app/Contents/Resources/ollama` or the same under `~/Applications`, its team `3MU9H2V9Y9` ("Developer ID Application: Infra Technologies, Inc"), and its identifier `ai.ollama.ollama`. Those values were read from the signed 0.40.21 binary with `codesign -dv`. The full requirement was verified with `codesign -R`: the Ollama binary passes and `/bin/ls` fails, and a unit test repeats this. Any failure is `LlmError::NotOllama` with a reason, for example "the program on the Ollama port is /path/x, not the ollama binary inside Ollama.app". A Homebrew build from source is not signed by Ollama, so it is refused. Users need Ollama.app. Other platforms have no probe and refuse. Residual risk: T39 and T40.

**Timeouts.** Connect 2 s, response headers and first token 30 s, idle between tokens 15 s, metadata calls 10 s. Cancelling the token, dropping the stream, or a timeout ends the stream and closes the TCP connection. Tests show that the server sees the close. The 60 s total answer budget belongs to the answer engine (Prompt 20), which owns the cancel token.

**Governor.** `Governed<P>` wraps a provider. `generate_stream` first acquires a `WorkClass::Llm` permit (cancel while waiting returns `Cancelled`), and the permit lives until the stream returns `Done`, an error or `None`, or is dropped. While an `Llm` permit is held, the governor's `allowed()` turns off `Embed` and `Backfill`. Running permits see `should_yield()`, and new ones wait. STT and diarization continue, so a meeting being transcribed is not stalled by a question.

**No content in logs.** The crate logs status codes, counts and durations only. `Message`, `GenerateRequest` and `Token` print lengths in `Debug`. Server error text is dropped. `tests/no_content_logs.rs` runs a full, a cancelled and a failed chat plus metadata calls under a global TRACE subscriber that captures every crate in the process, and asserts that no marker from the system prompt, context, question or answer appears. CI runs it with `--release`.

**Cloud.** The `cloud-providers` feature is still a `compile_error!`.

**Testing 19 (2026-12-16, Ollama 0.40.21, Apple silicon).** `crates/aftersight-daemon/tests/ollama_process.rs::real_ollama_says_hello` (`#[ignore]`) passed the real process check (signed `Ollama.app` binary on `127.0.0.1:11434`), pinned the model by its `/api/tags` digest, and streamed "Say hello":

| Model | First token | Whole answer | Note |
|---|---|---|---|
| qwen3:1.7B (Q8, 1.36 GB) | 7,717 ms | 7,840 ms | cold: includes loading the model |
| qwen3:1.7B | 58 ms, 22 ms | 163 ms, 128 ms | warm, two runs |
| llama3:latest (8B, 4.66 GB) | 55 ms | 1,001 ms | |

Ollama's own server log for the run (default verbosity, no `OLLAMA_DEBUG`) had request lines (method, path, status, duration) and no prompt or answer text.
