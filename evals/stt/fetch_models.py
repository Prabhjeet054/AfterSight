#!/usr/bin/env python3
"""Fetch speech-to-text models named in models/manifest.json into evals/stt/.cache.

    python3 -I evals/stt/fetch_models.py                 # every stt model
    python3 -I evals/stt/fetch_models.py whisper-small   # just these

Each file (the weights and any companion files) is downloaded from the
manifest's pinned URL and kept only if its size and SHA-256 match the
manifest. Nothing else is sent: a generic User-Agent, no cookies, no
identifying headers. The cache is gitignored. Files already present and
matching are not downloaded again.

The eval binary installs these bytes through the real ModelStore (re-verified
there), so engines are only ever opened from a VerifiedModelPath.
"""

import hashlib
import json
import os
import sys
import tempfile
import urllib.request

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
CACHE = os.path.join(ROOT, "evals", "stt", ".cache", "models")


def stt_models():
    with open(os.path.join(ROOT, "models", "manifest.json"), encoding="utf-8") as handle:
        manifest = json.load(handle)
    return [model for model in manifest["models"] if model["kind"] == "stt"]


def files_of(model):
    """(name, url, sha256, size) for the primary file and each companion."""
    primary = model["url"].rsplit("/", 1)[1]
    yield primary, model["url"], model["sha256"], model["size_bytes"]
    for extra in model.get("files", []):
        yield extra["name"], extra["url"], extra["sha256"], extra["size_bytes"]


def digest(path):
    sha = hashlib.sha256()
    with open(path, "rb") as handle:
        for block in iter(lambda: handle.read(1 << 20), b""):
            sha.update(block)
    return sha.hexdigest()


def fetch(url, sha256, size, dest):
    if os.path.exists(dest) and os.path.getsize(dest) == size and digest(dest) == sha256:
        return False
    if not url.startswith("https://"):
        raise SystemExit(f"refusing a non-https URL: {url}")
    os.makedirs(os.path.dirname(dest), exist_ok=True)
    request = urllib.request.Request(url, headers={"User-Agent": "eval-fetch/1"})
    sha = hashlib.sha256()
    written = 0
    handle, tmp = tempfile.mkstemp(dir=os.path.dirname(dest), prefix=".part-")
    try:
        with os.fdopen(handle, "wb") as out, urllib.request.urlopen(request, timeout=60) as response:
            while True:
                block = response.read(1 << 20)
                if not block:
                    break
                written += len(block)
                if written > size:
                    raise SystemExit(f"{url}: larger than the manifest's {size} bytes")
                sha.update(block)
                out.write(block)
        if written != size or sha.hexdigest() != sha256:
            raise SystemExit(f"{url}: size or SHA-256 does not match the manifest")
        os.replace(tmp, dest)
        tmp = None
    finally:
        if tmp and os.path.exists(tmp):
            os.unlink(tmp)
    return True


def main(argv):
    wanted = set(argv)
    models = [model for model in stt_models() if not wanted or model["id"] in wanted]
    missing = wanted - {model["id"] for model in models}
    if missing:
        raise SystemExit(f"not stt models in the manifest: {sorted(missing)}")
    for model in models:
        for name, url, sha256, size in files_of(model):
            dest = os.path.join(CACHE, model["id"], name)
            fetched = fetch(url, sha256, size, dest)
            print(f"{model['id']}/{name}: {'fetched' if fetched else 'cached'} ({size} bytes)")
    print(CACHE)


if __name__ == "__main__":
    main(sys.argv[1:])
