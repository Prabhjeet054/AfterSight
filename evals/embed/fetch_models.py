#!/usr/bin/env python3
"""Fetch the text-embedding models named in models/manifest.json into evals/embed/.cache.

    python3 -I evals/embed/fetch_models.py

Every file of each kind text_embed model (the ONNX weights and tokenizer.json)
is downloaded from the manifest's pinned URL and kept only if its size and
SHA-256 match. A generic User-Agent; nothing else is sent. The download and
check are the ones evals/stt/fetch_models.py uses. The embedder's tests and
benchmark install these bytes through the real ModelStore.
"""

import json
import os
import runpy
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
CACHE = os.path.join(ROOT, "evals", "embed", ".cache", "models")


def main():
    stt = runpy.run_path(os.path.join(ROOT, "evals", "stt", "fetch_models.py"))
    with open(os.path.join(ROOT, "models", "manifest.json"), encoding="utf-8") as handle:
        manifest = json.load(handle)
    for model in [model for model in manifest["models"] if model["kind"] == "text_embed"]:
        for name, url, sha256, size in stt["files_of"](model):
            dest = os.path.join(CACHE, model["id"], name)
            fetched = stt["fetch"](url, sha256, size, dest)
            print(f"{model['id']}/{name}: {'fetched' if fetched else 'cached'} ({size} bytes)")
    print(CACHE)


if __name__ == "__main__":
    main()
    sys.exit(0)
