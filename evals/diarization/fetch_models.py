#!/usr/bin/env python3
"""Fetch the diarization models named in models/manifest.json into evals/diarization/.cache.

    python3 -I evals/diarization/fetch_models.py

The speaker segmentation (kind diarize_seg) and speaker embedding (kind
speaker_embed) models are downloaded from the manifest's pinned URLs (GitHub
release assets redirect to GitHub's CDN, as the model store allows) and kept
only if size and SHA-256 match. A generic User-Agent; nothing else is sent.
The download and check are the ones evals/stt/fetch_models.py uses.
"""

import os
import runpy
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
CACHE = os.path.join(ROOT, "evals", "diarization", ".cache", "models")
KINDS = ("diarize_seg", "speaker_embed")


def main():
    stt = runpy.run_path(os.path.join(ROOT, "evals", "stt", "fetch_models.py"))
    import json

    with open(os.path.join(ROOT, "models", "manifest.json"), encoding="utf-8") as handle:
        manifest = json.load(handle)
    models = [model for model in manifest["models"] if model["kind"] in KINDS]
    for model in models:
        for name, url, sha256, size in stt["files_of"](model):
            dest = os.path.join(CACHE, model["id"], name)
            fetched = stt["fetch"](url, sha256, size, dest)
            print(f"{model['id']}/{name}: {'fetched' if fetched else 'cached'} ({size} bytes)")
    print(CACHE)


if __name__ == "__main__":
    main()
    sys.exit(0)
