# Recommended models

Aftersight runs every model on this Mac. Chat uses a model you install in
Ollama.app; Aftersight pins it by digest and talks to it only on loopback
(ADR 0027, ADR 0037). This page records which chat models are recommended
and how each did on the prompt-injection eval. Speech-to-text picks and
picks by RAM size are added for the 0.2.0 release (Phase 1 Prompt 30).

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
