# evals/chat

The "ask your history" engine (ADR 0037) with a real local model, over the
synthetic 30-day history of [`evals/retrieval`](../retrieval/README.md).

```sh
python3 -I evals/embed/fetch_models.py      # once: the search model
ollama pull llama3                           # once: a 7-8B instruct model
# with Ollama.app running:
cargo run --profile eval -p aftersight-daemon --example chat_eval
```

`AFTERSIGHT_CHAT_MODEL` picks another installed model. The run builds and
indexes the corpus (as the retrieval eval does), then asks 20 of its
queries (every fifth, `q001`, `q006`, ...) through `AnswerEngine` with
`read_audio`, the real Ollama provider (loopback, pinned digest, the
signed-binary check) and the fixed system prompt. The clock is the evening
after the last day of the history, UTC.

Output (git-ignored): `.cache/answers.md`, every answer with its citations
mapped to corpus labels, and `.cache/results.json`.

## Measures

- Grounded-answer rate: answers with at least one valid citation that are
  not the "I couldn't find that in your history" line.
- Citation precision against labels: citations whose frame or segment is
  labelled relevant (grade 1 or 2) for the query, over all citations. This
  is a lower bound: an unlabelled filler frame that does support the
  answer counts as wrong.
- Spot-check: 10 answers read by hand, each citation judged as supporting
  the sentence it follows or not. Recorded in [`report.md`](report.md).
