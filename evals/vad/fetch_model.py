#!/usr/bin/env python3
"""Fetch the Silero VAD model named in models/manifest.json into evals/vad/.cache.

    python3 -I evals/vad/fetch_model.py

The file is downloaded from the manifest's pinned URL and kept only if its
size and SHA-256 match the manifest. Nothing else is sent: a generic
User-Agent, no cookies, no identifying headers. The cache is gitignored.
Prints the model's path.
"""

import hashlib
import json
import os
import sys
import tempfile
import urllib.request

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
CACHE = os.path.join(ROOT, "evals", "vad", ".cache")
MODEL_ID = "silero-vad"


def entry():
    with open(os.path.join(ROOT, "models", "manifest.json"), encoding="utf-8") as handle:
        manifest = json.load(handle)
    for model in manifest["models"]:
        if model["id"] == MODEL_ID:
            return model
    raise SystemExit(f"{MODEL_ID} is not in models/manifest.json")


def digest(path):
    sha = hashlib.sha256()
    with open(path, "rb") as handle:
        for block in iter(lambda: handle.read(1 << 16), b""):
            sha.update(block)
    return sha.hexdigest()


def main():
    model = entry()
    dest = os.path.join(CACHE, f"{MODEL_ID}-{model['sha256'][:16]}.onnx")
    if os.path.exists(dest) and digest(dest) == model["sha256"]:
        print(dest)
        return 0
    if not model["url"].startswith("https://"):
        raise SystemExit("refusing a non-https model url")
    os.makedirs(CACHE, mode=0o700, exist_ok=True)
    request = urllib.request.Request(model["url"], headers={"User-Agent": "model-fetch"})
    fd, partial = tempfile.mkstemp(dir=CACHE, suffix=".partial")
    try:
        size = 0
        sha = hashlib.sha256()
        with os.fdopen(fd, "wb") as out, urllib.request.urlopen(request, timeout=60) as response:
            while True:
                block = response.read(1 << 16)
                if not block:
                    break
                size += len(block)
                if size > model["size_bytes"]:
                    raise SystemExit("download is larger than the manifest says")
                sha.update(block)
                out.write(block)
        if size != model["size_bytes"] or sha.hexdigest() != model["sha256"]:
            raise SystemExit(
                f"hash mismatch: got {size} bytes {sha.hexdigest()}, "
                f"want {model['size_bytes']} bytes {model['sha256']}"
            )
        os.replace(partial, dest)
    finally:
        if os.path.exists(partial):
            os.unlink(partial)
    print(dest)
    return 0


if __name__ == "__main__":
    sys.exit(main())
