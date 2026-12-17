"""Turn a model file (`*.model.json`, version 1) into a `.s6mo` file a server can send.

    python tools/s6mo.py models/kiosk.model.json stream/kiosk.s6mo

The `.s6mo` holds the same parts (version 2 of FasterMP's model file, with each part's box) and is
sent as a download, so it may be larger than a `models =` file: up to 16 MB. The server checks it
in full when the resource starts. See docs/modding/own-models.md.
"""
import json
import struct
import sys


def part_bytes(p):
    out = struct.pack("<BH", p["lod"], p["part"])
    for length, sha in (p["points"], p["triangles"]):
        digest = bytes.fromhex(sha)
        if len(digest) != 32:
            raise ValueError("a SHA-256 is 64 hex digits")
        out += digest + struct.pack("<I", length)
    out += struct.pack("<6f", *p["low"], *p["high"])
    out += struct.pack("<II", len(p["corners"]), len(p["faces"]))
    for c in p["corners"]:
        if len(c) != 6:
            raise ValueError("a corner is [x, y, z, nx, ny, nz]")
        out += struct.pack("<6f", *c) + b"\xff\xff\xff\xff"
    for f in p["faces"]:
        if len(f) != 3:
            raise ValueError("a face is three corner numbers")
        out += struct.pack("<3I", *f)
    return out


def convert(model):
    if model.get("version") != 1 or not 1 <= len(model.get("parts", [])) <= 64:
        raise ValueError("expected a version 1 model file with 1 to 64 parts")
    parts = model["parts"]
    return b"S6MO" + struct.pack("<HH", 2, len(parts)) + b"".join(part_bytes(p) for p in parts)


def main(args):
    if len(args) != 2:
        print(__doc__.strip())
        return 2
    with open(args[0], encoding="utf-8") as f:
        data = convert(json.load(f))
    if len(data) > 16 << 20:
        print("larger than a model may be (16 MB)")
        return 1
    with open(args[1], "wb") as f:
        f.write(data)
    print(f"{args[1]}: {len(data)} bytes")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
