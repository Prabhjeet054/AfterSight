#!/usr/bin/env python3
"""Build the speech-to-text eval fixtures in evals/stt/.cache/fixtures.

    python3 -I evals/stt/fixtures.py            # both sets
    python3 -I evals/stt/fixtures.py librispeech
    python3 -I evals/stt/fixtures.py meetings
    python3 -I evals/stt/fixtures.py pipeline   # clips for the real-engine tests

LibriSpeech (CC BY 4.0, V. Panayotov, G. Chen, D. Povey, S. Khudanpur,
"LibriSpeech: an ASR corpus based on public domain audio books", ICASSP 2015;
openslr.org/12): test-clean.tar.gz is downloaded once from an OpenSLR mirror
and kept only if its MD5 matches the publisher's md5sum.txt (pinned below;
both mirrors list the same value). Its SHA-256 is recorded in
librispeech_subset.json on first use and checked after that. A fixed subset of 100
utterances of at most 29.5 s (round-robin over the 40 speakers, utterance ids
in sorted order) is listed with each file's SHA-256 and reference text in
librispeech_subset.json, which is committed; later runs check every file
against it. FLAC is decoded to 16 kHz mono WAV with afconvert (macOS).

Meetings: the 20 dialogues in meetings.json (written for this eval) are
spoken with two macOS system voices, alternating, with 400 ms between turns.
The generated audio stays in the gitignored cache.

Downloads send a generic User-Agent and nothing else.
"""

import hashlib
import json
import os
import struct
import subprocess
import sys
import tarfile
import tempfile
import urllib.request
import wave

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
HERE = os.path.join(ROOT, "evals", "stt")
CACHE = os.path.join(HERE, ".cache")
FIXTURES = os.path.join(CACHE, "fixtures")

ARCHIVE = {
    "name": "test-clean.tar.gz",
    "mirrors": [
        "https://openslr.trmal.net/resources/12/test-clean.tar.gz",
        "https://openslr.elda.org/resources/12/test-clean.tar.gz",
    ],
    # From the publisher's md5sum.txt (identical on both mirrors).
    "md5": "32fa31d27d2e1cad72775fee3f4849a9",
    # About 346 MB; anything far larger is refused while downloading.
    "max_size": 400_000_000,
}
SUBSET = os.path.join(HERE, "librispeech_subset.json")
SUBSET_SIZE = 100
MAX_SECONDS = 29.5


def sha256_of(data):
    return hashlib.sha256(data).hexdigest()


def md5_of_file(path):
    md5 = hashlib.md5()
    with open(path, "rb") as handle:
        for block in iter(lambda: handle.read(1 << 20), b""):
            md5.update(block)
    return md5.hexdigest()


def fetch_archive():
    dest = os.path.join(CACHE, "librispeech", ARCHIVE["name"])
    if os.path.exists(dest) and md5_of_file(dest) == ARCHIVE["md5"]:
        return dest
    os.makedirs(os.path.dirname(dest), exist_ok=True)
    last = None
    for url in ARCHIVE["mirrors"]:
        handle, tmp = tempfile.mkstemp(dir=os.path.dirname(dest), prefix=".part-")
        try:
            md5 = hashlib.md5()
            written = 0
            request = urllib.request.Request(url, headers={"User-Agent": "eval-fetch/1"})
            with os.fdopen(handle, "wb") as out, urllib.request.urlopen(request, timeout=60) as response:
                while True:
                    block = response.read(1 << 20)
                    if not block:
                        break
                    written += len(block)
                    if written > ARCHIVE["max_size"]:
                        raise ValueError("larger than expected")
                    md5.update(block)
                    out.write(block)
            if md5.hexdigest() != ARCHIVE["md5"]:
                raise ValueError("MD5 does not match OpenSLR's md5sum.txt")
            os.replace(tmp, dest)
            return dest
        except Exception as error:  # try the next mirror
            last = f"{url}: {error}"
        finally:
            if os.path.exists(tmp):
                os.unlink(tmp)
    raise SystemExit(f"could not download LibriSpeech test-clean ({last})")


def flac_seconds(data):
    """Duration from the FLAC STREAMINFO block."""
    if data[:4] != b"fLaC" or len(data) < 42:
        raise ValueError("not FLAC")
    info = data[8:42]
    packed = struct.unpack(">Q", info[10:18])[0]
    rate = packed >> 44
    total = packed & ((1 << 36) - 1)
    return total / rate


def read_archive(path):
    """utterance id -> (flac bytes, text), and the archive's SHA-256."""
    sha = hashlib.sha256()
    with open(path, "rb") as handle:
        for block in iter(lambda: handle.read(1 << 20), b""):
            sha.update(block)
    flacs, texts = {}, {}
    with tarfile.open(path, "r:gz") as archive:
        for member in archive:
            if not member.isfile():
                continue
            name = os.path.basename(member.name)
            data = archive.extractfile(member).read()
            if name.endswith(".flac"):
                flacs[name[:-5]] = data
            elif name.endswith(".trans.txt"):
                for line in data.decode("utf-8").splitlines():
                    utterance, _, text = line.partition(" ")
                    texts[utterance] = text.strip()
    return {key: (flacs[key], texts[key]) for key in flacs if key in texts}, sha.hexdigest()


def choose(utterances):
    by_speaker = {}
    for key in sorted(utterances):
        if flac_seconds(utterances[key][0]) <= MAX_SECONDS:
            by_speaker.setdefault(key.split("-")[0], []).append(key)
    chosen, round_ = [], 0
    while len(chosen) < SUBSET_SIZE:
        added = False
        for speaker in sorted(by_speaker):
            if round_ < len(by_speaker[speaker]) and len(chosen) < SUBSET_SIZE:
                chosen.append(by_speaker[speaker][round_])
                added = True
        if not added:
            break
        round_ += 1
    return sorted(chosen)


def to_wav(data, suffix, dest):
    with tempfile.TemporaryDirectory() as tmp:
        source = os.path.join(tmp, "in" + suffix)
        with open(source, "wb") as handle:
            handle.write(data)
        subprocess.run(
            ["afconvert", "-f", "WAVE", "-d", "LEI16@16000", "-c", "1", source, dest],
            check=True,
        )


def librispeech():
    archive = fetch_archive()
    utterances, archive_sha = read_archive(archive)
    if os.path.exists(SUBSET):
        with open(SUBSET, encoding="utf-8") as handle:
            subset = json.load(handle)
        if subset["archive_sha256"] != archive_sha:
            raise SystemExit("the archive's SHA-256 differs from librispeech_subset.json")
    else:
        keys = choose(utterances)
        subset = {
            "about": "LibriSpeech test-clean subset (CC BY 4.0, openslr.org/12): reference text and FLAC SHA-256 per utterance. Built by fixtures.py.",
            "archive": ARCHIVE["name"],
            "archive_md5": ARCHIVE["md5"],
            "archive_sha256": archive_sha,
            "utterances": [
                {
                    "id": key,
                    "flac_sha256": sha256_of(utterances[key][0]),
                    "seconds": round(flac_seconds(utterances[key][0]), 2),
                    "text": utterances[key][1],
                }
                for key in keys
            ],
        }
        with open(SUBSET, "w", encoding="utf-8") as handle:
            json.dump(subset, handle, indent=1)
            handle.write("\n")
    out = os.path.join(FIXTURES, "librispeech")
    os.makedirs(out, exist_ok=True)
    for item in subset["utterances"]:
        data, _ = utterances[item["id"]]
        if sha256_of(data) != item["flac_sha256"]:
            raise SystemExit(f"{item['id']}: FLAC does not match librispeech_subset.json")
        dest = os.path.join(out, item["id"] + ".wav")
        if not os.path.exists(dest):
            to_wav(data, ".flac", dest)
    print(f"librispeech: {len(subset['utterances'])} clips in {out}")


def voice_wav(voice, text, dest):
    subprocess.run(
        ["say", "-v", voice, "--file-format=WAVE", "--data-format=LEI16@16000", "-o", dest, text],
        check=True,
    )


def meetings():
    with open(os.path.join(HERE, "meetings.json"), encoding="utf-8") as handle:
        spec = json.load(handle)
    out = os.path.join(FIXTURES, "meetings")
    os.makedirs(out, exist_ok=True)
    pause = b"\x00\x00" * 6_400
    for dialogue in spec["dialogues"]:
        dest = os.path.join(out, dialogue["id"] + ".wav")
        frames = []
        with tempfile.TemporaryDirectory() as tmp:
            for index, turn in enumerate(dialogue["turns"]):
                path = os.path.join(tmp, f"{index}.wav")
                voice_wav(spec["voices"][index % 2], turn, path)
                with wave.open(path) as part:
                    assert part.getframerate() == 16_000 and part.getnchannels() == 1
                    frames.append(part.readframes(part.getnframes()))
        audio = pause.join(frames)
        seconds = len(audio) / 32_000
        if seconds > 30:
            raise SystemExit(f"{dialogue['id']} is {seconds:.1f} s; keep dialogues under 30 s")
        with wave.open(dest, "wb") as handle:
            handle.setnchannels(1)
            handle.setsampwidth(2)
            handle.setframerate(16_000)
            handle.writeframes(audio)
    print(f"meetings: {len(spec['dialogues'])} clips in {out}")


# Fixtures for the real-engine tests in aftersight-audio (stt_real_tests.rs).
# The secrets are the test card number and a made-up code, spoken.
SPOKEN = {
    "secret_card": "My card number is four one one one, one one one one, one one one one, one one one one.",
    "secret_code": "The verification code is 4 8 2 9 1 3.",
}
# About 40 s of speech with no sentence break, so the chunker has to cut it at
# 30 s in the middle of a clause.
BOUNDARY = (
    "We started the morning by checking the build machines, then we moved the old reports "
    "to the archive, then we cleaned up the shared calendar, then we wrote notes for the "
    "design review, then we fixed the broken link on the settings page, then we tested the "
    "export on a slow laptop, then we answered the questions from the support team, then we "
    "planned the next sprint with the whole group, then we updated the release checklist, "
    "then we moved the team meeting to Thursday afternoon, then we ordered new chairs for "
    "the quiet room, then we read the feedback from the beta testers, then we wrote a short "
    "summary for the managers, "
    "and finally we went home early because everything was done"
)


def pipeline_fixtures():
    out = os.path.join(FIXTURES, "pipeline")
    os.makedirs(out, exist_ok=True)
    for name, text in [*SPOKEN.items(), ("boundary", BOUNDARY)]:
        voice_wav("Samantha", text, os.path.join(out, name + ".wav"))
    with open(os.path.join(out, "boundary.txt"), "w", encoding="utf-8") as handle:
        handle.write(BOUNDARY + "\n")
    print(f"pipeline: {len(SPOKEN) + 1} clips in {out}")


def main(argv):
    wanted = set(argv) or {"librispeech", "meetings", "pipeline"}
    if "pipeline" in wanted:
        pipeline_fixtures()
    if "meetings" in wanted:
        meetings()
    if "librispeech" in wanted:
        librispeech()


if __name__ == "__main__":
    main(sys.argv[1:])
