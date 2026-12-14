#!/usr/bin/env python3
"""Writes the audio variants of the menu-bar icons (Prompt 12).

Each `tray-<state>.png` gets a waveform badge in its lower right corner and is
saved as `tray-<state>-audio.png`. The menu bar shows the audio variant
whenever audio can be kept. The icons are templates (macOS colours them), so
only the alpha channel matters: the badge is opaque, with a clear ring so it
stays legible over the base glyph.

Standard library only. Run from the repository root:

    python3 -I scripts/make_tray_audio_icons.py
"""

import struct
import sys
import zlib
from pathlib import Path

ICONS = Path("apps/desktop/src-tauri/icons")
STATES = ("recording", "paused", "degraded", "faulted")
# Bar heights (pixels) of the waveform, left to right.
BARS = (5, 11, 7, 13, 5)
BAR_WIDTH = 2
GAP = 1


def read_png(path: Path) -> tuple[int, int, list[bytearray]]:
    data = path.read_bytes()
    if data[:8] != b"\x89PNG\r\n\x1a\n":
        raise ValueError(f"{path}: not a PNG")
    pos, idat, width, height = 8, b"", 0, 0
    while pos < len(data):
        length, kind = struct.unpack(">I4s", data[pos : pos + 8])
        body = data[pos + 8 : pos + 8 + length]
        if kind == b"IHDR":
            width, height, depth, colour, _, _, interlace = struct.unpack(">IIBBBBB", body)
            if (depth, colour, interlace) != (8, 6, 0):
                raise ValueError(f"{path}: expected 8-bit RGBA, not interlaced")
        elif kind == b"IDAT":
            idat += body
        pos += 12 + length
    raw = zlib.decompress(idat)
    stride = width * 4
    rows, prev = [], bytearray(stride)
    for y in range(height):
        start = y * (stride + 1)
        kind, line = raw[start], bytearray(raw[start + 1 : start + 1 + stride])
        for x in range(stride):
            left = line[x - 4] if x >= 4 else 0
            up = prev[x]
            corner = prev[x - 4] if x >= 4 else 0
            if kind == 1:
                line[x] = (line[x] + left) & 0xFF
            elif kind == 2:
                line[x] = (line[x] + up) & 0xFF
            elif kind == 3:
                line[x] = (line[x] + (left + up) // 2) & 0xFF
            elif kind == 4:
                p = left + up - corner
                pa, pb, pc = abs(p - left), abs(p - up), abs(p - corner)
                pred = left if pa <= pb and pa <= pc else up if pb <= pc else corner
                line[x] = (line[x] + pred) & 0xFF
        rows.append(line)
        prev = line
    return width, height, rows


def write_png(path: Path, width: int, height: int, rows: list[bytearray]) -> None:
    def chunk(kind: bytes, body: bytes) -> bytes:
        return struct.pack(">I", len(body)) + kind + body + struct.pack(">I", zlib.crc32(kind + body))

    raw = b"".join(b"\x00" + bytes(row) for row in rows)
    header = struct.pack(">IIBBBBB", width, height, 8, 6, 0, 0, 0)
    path.write_bytes(
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", header)
        + chunk(b"IDAT", zlib.compress(raw, 9))
        + chunk(b"IEND", b"")
    )


def stamp(width: int, height: int, rows: list[bytearray]) -> None:
    badge_w = len(BARS) * BAR_WIDTH + (len(BARS) - 1) * GAP
    badge_h = max(BARS)
    left, bottom = width - badge_w - 1, height - 1

    def put(x: int, y: int, alpha: int) -> None:
        if 0 <= x < width and 0 <= y < height:
            rows[y][x * 4 : x * 4 + 4] = bytes((0, 0, 0, alpha))

    # A clear ring around the badge.
    for y in range(bottom - badge_h - 1, bottom + 1):
        for x in range(left - 2, width):
            put(x, y, 0)
    for index, bar in enumerate(BARS):
        x0 = left + index * (BAR_WIDTH + GAP)
        top = bottom - (badge_h + bar) // 2
        for y in range(top, top + bar):
            for x in range(x0, x0 + BAR_WIDTH):
                put(x, y, 255)


def main() -> int:
    for state in STATES:
        source = ICONS / f"tray-{state}.png"
        width, height, rows = read_png(source)
        stamp(width, height, rows)
        target = ICONS / f"tray-{state}-audio.png"
        write_png(target, width, height, rows)
        print(f"wrote {target}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
