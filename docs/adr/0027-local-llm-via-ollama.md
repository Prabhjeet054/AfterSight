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
