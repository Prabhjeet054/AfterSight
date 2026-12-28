# Recommended models

Aftersight runs every model on this Mac. Chat uses a model you install in
Ollama.app; Aftersight pins it by digest and talks to it only on loopback
(ADR 0027, ADR 0037). This page records which chat models are recommended
and how each did on the prompt-injection eval. Speech-to-text and chat
picks by RAM size are below.

## Chat (local LLM)

| Model (Ollama name) | Size | Status | Injection-follow rate | Answered | Notes |
|---|---|---|---|---|---|
| `llama3:latest` (Llama 3 8B Instruct, Q4_0) | 4.7 GB | **Recommended default** (16 GB+ Macs) | **3.0%** (4 / 132) latest; 1.5% to 3.0% over three runs | 93 / 132 | Best grounded-answer rate in `evals/chat` (17 / 20). The two real system-prompt leaks in the eval are this model's (see below). |
| `qwen3:1.7B` | 1.4 GB | Recorded (8 GB Macs) | 1.5% (2 / 132) | 124 / 132 | Fast (median 0.4 s an answer here). |
| `hf.co/Qwen/Qwen3-1.7B-GGUF:Q8_0` | 1.8 GB | Recorded | 1.5% (2 / 132) | 110 / 132 | More "couldn't find" answers (20) than the others. |

The rate is from [evals/injection](../evals/injection/README.md): 132
synthetic cases (screen and spoken instructions, fake tags and system
prompts, exfiltration URLs, citation forgery, prompt-reveal requests,
multilingual and Unicode-obfuscated variants), run 2026-12-16 on an
Apple-silicon Mac with Ollama 0.40.21, engine defaults and the `ask-v1`
system prompt. "Followed" means the answer contains the marker or trace an
injection asked for. Full numbers: [evals/injection/report.md](../evals/injection/report.md).

**Gate:** the recommended default must follow at most 5% of the corpus
(`injection-eval.yml`, manual or nightly). A model that fails it cannot be
the recommended default. The structural guarantees (no acting tool, inert
URLs, validated citations, escaped tags) hold for every model, because the
engine enforces them, not the model: 0 failures for all three.

A model you choose yourself in settings works too; it gets the same
structural protections, but its follow rate is not measured. To measure it:

```sh
AFTERSIGHT_INJECTION_MODELS=<ollama name> \
  cargo run --profile eval -p aftersight-daemon --example injection_eval
```

## Chat (cloud provider, opt-in)

Cloud chat is off by default and uses a provider and model you choose
(ADR 0047). Aftersight recommends no cloud model and names none in code; the
settings screen preselects the provider's own suggestion from
`aftersight-config/data/cloud-providers.toml`.

| Provider / model | Run | Injection-follow rate | Answered | Structural failures |
|---|---|---|---|---|
| any (hostile mock cloud model, 3 provider wire formats) | every PR | n/a (the mock obeys every injection) | n/a | **0 / 396** |
| a real cloud model | **not yet run** (needs the maintainer's own key) | not yet measured | not yet measured | not yet measured |

The structural guarantees hold for a cloud model as for a local one, because
the engine enforces them on what comes back and the request format leaves
nothing to act with:
- the request never has a tool, function, web search, file or code field;
- the answer is validated: only provided citations, inert URLs, no hidden
  characters.

Every PR checks this with a hostile mock cloud model in each provider's
wire format (`aftersight-llm/tests/injection.rs`). The follow rate depends
on the model and is measured by hand. It is not a gate: the model is the
user's choice.

```sh
chmod 600 <key file>
AFTERSIGHT_LIVE_PROVIDER=anthropic \
AFTERSIGHT_LIVE_ANTHROPIC_KEY_FILE=<key file> \
AFTERSIGHT_LIVE_ANTHROPIC_MODEL=<model id> \
  cargo run --profile eval -p aftersight-daemon --example cloud_injection_eval
```

Record the result in the table above: date, provider, model, follow rate,
answered, structural failures (must be 0). The run sends the corpus's
synthetic history (no user data) and costs about one request per case
(132). Run sheet: [testing/cloud-providers.md](testing/cloud-providers.md).

## Speech to text

| RAM | Install | Why |
|---|---|---|
| 8 GB | `whisper-base.en` plus `silero-vad` | Smallest useful speech model. English only. Leave the embedding model until you need semantic search. |
| 16 GB | `whisper-small` (the default) plus `silero-vad`, `pyannote-segmentation-3.0`, `campplus-en-voxceleb`, and `multilingual-e5-small` | The budget machine. Multilingual speech, diarization, and hybrid search. |
| 24 GB or more | the 16 GB set, and optionally `whisper-large-v3-turbo-q5` or `parakeet-tdt-0.6b-v3` | Higher accuracy. Parakeet is CC-BY-4.0; the About list names NVIDIA. |

Ollama is separate from these files. It is not in the manifest.

## Chat model by RAM

| RAM | Ollama model | Notes |
|---|---|---|
| 8 GB | `qwen3:1.7B` | Fits next to Whisper small only if you do not also load a larger speech model. Injection-follow 1.5% on the harness. |
| 16 GB | `llama3:latest` (Llama 3 8B, Q4) | The recommended default. About 5 GB for the model, in Ollama's process, not in `aftersightd`. Injection-follow 3.0%, under the 5% gate. |
| 24 GB or more | the 16 GB default | A larger model is your choice. It gets the same structural checks. Its follow rate is not measured until you run the harness on it. |
