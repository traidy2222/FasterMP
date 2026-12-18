"""Bake a resource's own-model placements into a few big models, so a map with many own models
needs only a few donors.

    python tools/bake-map.py resources/mymap out/ [--cell 200] [--most-donors 39]

Every named model takes one donor prop, and a server has only so many (39 today). A map rarely
moves its props, so the placements of named models are merged by area: each cell of the grid
becomes one named model holding every copy in it, where and how it stands, and the map places that
model once. A map of 500 own props over a few hundred metres then needs a handful of donors, not
500.

What is baked: placements of this resource's named models that are frozen, turned any way. The
rest stays as it is: stock models, movable copies, and the named models they use. Solid and non-solid copies bake apart. A cell over what one part holds
(65,535 corners or faces) is split in four until each piece fits. Named models no placement uses
any more are left out, so they take no donor. Only the finest detail level is baked.

The baked resource is written to <out>/<resource>; when it needs more than one resource can hold
(16 model files, 16 MiB of models), the rest go to <out>/<resource>_2, _3, ... each with its own
map. Copy them into the server's resources folder in place of the original.
"""
import argparse
import json
import math
import re
import shutil
import sys
import tomllib
from pathlib import Path

MOST_CORNERS = 65_535
MOST_FACES = 65_535
MOST_FILES = 16
MOST_BYTES = 16 * 1024 * 1024
MOST_REACH = 1000.0
NAME = re.compile(r"^[a-z0-9_]{1,48}$")


class Refused(Exception):
    pass


def turning(rotation):
    """The matrix the game turns an object of map `rotation` (degrees about x, y, z) by. Map
    entries are set with rotation order 2, which is Rz . Rx . Ry: measured live 2026-12-18 (an
    object at 30, 20, 45: its axes matched this order exactly and no other within 0.12)."""
    x, y, z = (math.radians(a) for a in rotation)
    cx, sx, cy, sy, cz, sz = math.cos(x), math.sin(x), math.cos(y), math.sin(y), math.cos(z), math.sin(z)
    return (
        (cz * cy - sz * sx * sy, -sz * cx, cz * sy + sz * sx * cy),
        (sz * cy + cz * sx * sy, cz * cx, sz * sy - cz * sx * cy),
        (-cx * sy, sx, cx * cy),
    )


def turn(v, m):
    return tuple(m[i][0] * v[0] + m[i][1] * v[1] + m[i][2] * v[2] for i in range(3))


def finest(model):
    return min(model["parts"], key=lambda p: p.get("lod", 0))


def bakeable(o, named):
    return o["model"] in named and o["frozen"]


def merge(copies, named, anchor):
    """One part holding every copy, placed relative to `anchor`."""
    corners, faces = [], []
    for o in copies:
        part = finest(named[o["model"]])
        m, pos = turning(o["rotation"]), o["pos"]
        base = len(corners)
        for c in part["corners"]:
            p, n = turn(c[:3], m), turn(c[3:], m)
            corners.append([round(p[k] + pos[k] - anchor[k], 4) for k in range(3)] + [round(x, 5) for x in n])
        faces.extend([a + base, b + base, c + base] for a, b, c in part["faces"])
    return corners, faces


def size(copies, named):
    corners = sum(len(finest(named[o["model"]])["corners"]) for o in copies)
    faces = sum(len(finest(named[o["model"]])["faces"]) for o in copies)
    return corners, faces


def split(copies, named):
    """`copies` in groups that each fit one part: halves in x and y until they do."""
    corners, faces = size(copies, named)
    if (corners <= MOST_CORNERS and faces <= MOST_FACES) or len(copies) == 1:
        return [copies]
    xs = sorted(o["pos"][0] for o in copies)
    ys = sorted(o["pos"][1] for o in copies)
    mx, my = xs[len(xs) // 2], ys[len(ys) // 2]
    quarters = {}
    for o in copies:
        quarters.setdefault((o["pos"][0] >= mx, o["pos"][1] >= my), []).append(o)
    if len(quarters) == 1:  # every copy on one spot: halve the list instead
        half = len(copies) // 2
        quarters = {0: copies[:half], 1: copies[half:]}
    return [g for q in quarters.values() for g in split(q, named)]


def anchor_of(copies):
    lo = [min(o["pos"][k] for o in copies) for k in range(3)]
    hi = [max(o["pos"][k] for o in copies) for k in range(3)]
    return [round((lo[0] + hi[0]) / 2, 3), round((lo[1] + hi[1]) / 2, 3), round(lo[2], 3)]


def reach(copies, anchor):
    far = max(o["distance"] + math.dist(o["pos"], anchor) for o in copies)
    return min(MOST_REACH, max(1.0, round(far, 1)))


def read_manifest(folder):
    text = (folder / "resource.toml").read_text(encoding="utf-8")
    return text, tomllib.loads(text)


def write_manifest(text, maps, models):
    for key, values in (("maps", maps), ("models", models)):
        line = f"{key} = [{', '.join(json.dumps(v) for v in values)}]"
        pattern = re.compile(rf"^{key}\s*=\s*\[[^\]]*\]", re.M)
        if pattern.search(text):
            text = pattern.sub(lambda _: line, text, count=1) if values else pattern.sub("", text, count=1)
        elif values:
            text = text.rstrip("\n") + "\n" + line + "\n"
    return re.sub(r"\n{3,}", "\n\n", text)


def bake(folder, cell=200.0):
    """The baked resources as [(name suffix, manifest text, {path: text})], and a report."""
    text, manifest = read_manifest(folder)
    named, stock = {}, {}
    for p in manifest.get("models", []):
        m = json.loads((folder / p).read_text(encoding="utf-8"))
        if "name" in m:
            named[m["name"]] = (p, m)
        else:
            stock[p] = (folder / p).read_text(encoding="utf-8")
    shapes = {n: m for n, (_, m) in named.items()}
    maps, groups, kept_names = {}, {}, set()
    baked = kept = 0
    for p in manifest.get("maps", []):
        m = json.loads((folder / p).read_text(encoding="utf-8"))
        rest = []
        for o in m.get("objects", []):
            if bakeable(o, shapes):
                key = (bool(o["solid"]), math.floor(o["pos"][0] / cell), math.floor(o["pos"][1] / cell))
                groups.setdefault(p, {}).setdefault(key, []).append(o)
                baked += 1
            else:
                rest.append(o)
                kept += o["model"] in shapes
                if o["model"] in shapes:
                    kept_names.add(o["model"])
        maps[p] = (m, rest)
    stem = re.sub(r"[^a-z0-9_]", "_", folder.name.lower())[:30] or "map"
    pieces = []  # (map path, model name, model text, map entry)
    for p, cells in groups.items():
        for key in sorted(cells):
            for copies in split(cells[key], shapes):
                name = f"{stem}_baked_{len(pieces) + 1}"
                if not NAME.match(name):
                    raise Refused(f"baked name {name!r} is not a model name")
                anchor = anchor_of(copies)
                corners, faces = merge(copies, shapes, anchor)
                model = json.dumps({"version": 1, "name": name, "parts": [{"lod": 0, "corners": corners, "faces": faces}]},
                                   separators=(",", ":"))
                entry = {"model": name, "pos": anchor, "rotation": [0, 0, 0], "solid": key[0], "frozen": True,
                         "distance": reach(copies, anchor)}
                pieces.append((p, name, model, entry, len(copies)))
    # The first resource keeps everything that isn't baked; baked pieces fill it, then more resources.
    first_models = {p: t for p, t in stock.items()}
    for n in sorted(kept_names):
        first_models[named[n][0]] = (folder / named[n][0]).read_text(encoding="utf-8")
    out = [{"models": first_models, "maps": {p: rest for p, (_, rest) in maps.items()}, "hide": {p: m.get("hide", []) for p, (m, _) in maps.items()}}]
    for p, name, model, entry, _ in pieces:
        path = f"models/{name}.model.json"
        r = out[-1]
        used = sum(len(t.encode()) for t in r["models"].values())
        if len(r["models"]) + 1 > MOST_FILES or used + len(model.encode()) > MOST_BYTES:
            if len(model.encode()) > MOST_BYTES:
                raise Refused(f"{name} alone is over 16 MiB: use a smaller --cell")
            out.append({"models": {}, "maps": {}, "hide": {}})
            r = out[-1]
        r["models"][path] = model
        r["maps"].setdefault(p, []).append(entry)
    results = []
    for i, r in enumerate(out):
        files = dict(r["models"])
        map_paths = []
        for p, objects in r["maps"].items():
            hide = r["hide"].get(p, [])
            if not objects and not hide:
                continue
            body = {"version": 1}
            if objects:
                body["objects"] = objects
            if hide:
                body["hide"] = hide
            files[p] = json.dumps(body, indent=1)
            map_paths.append(p)
        suffix = "" if i == 0 else f"_{i + 1}"
        if i == 0:
            mtext = write_manifest(text, map_paths, list(r["models"]))
        else:
            mtext = write_manifest("", map_paths, list(r["models"]))
        results.append((suffix, mtext, files))
    donors = len(pieces) + len(kept_names)
    report = {"baked copies": baked, "cells": len(pieces), "kept named copies": kept,
              "named models kept": len(kept_names), "named models dropped": len(named) - len(kept_names),
              "donors needed": donors, "resources": len(results)}
    return results, report


def write(folder, out, results):
    for suffix, mtext, files in results:
        dest = out / (folder.name + suffix)
        if dest.exists():
            raise Refused(f"{dest} exists: pick an empty output folder")
        if suffix == "":
            shutil.copytree(folder, dest, ignore=shutil.ignore_patterns("*.model.json", "*.map.json"))
        else:
            dest.mkdir(parents=True)
        (dest / "resource.toml").write_text(mtext, encoding="utf-8")
        for p, t in files.items():
            (dest / p).parent.mkdir(parents=True, exist_ok=True)
            (dest / p).write_text(t, encoding="utf-8")


def main(argv=None):
    a = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    a.add_argument("resource", type=Path)
    a.add_argument("out", type=Path)
    a.add_argument("--cell", type=float, default=200.0, help="grid cell in metres (default 200)")
    a.add_argument("--most-donors", type=int, default=39, help="warn above this many donors (default 39)")
    args = a.parse_args(argv)
    if not 10.0 <= args.cell <= 2000.0:
        print("--cell must be 10..2000 m", file=sys.stderr)
        return 2
    try:
        results, report = bake(args.resource, args.cell)
        write(args.resource, args.out, results)
    except (Refused, OSError, KeyError, ValueError, tomllib.TOMLDecodeError) as e:
        print(f"refused: {e}", file=sys.stderr)
        return 1
    for k, v in report.items():
        print(f"{k}: {v}")
    if report["donors needed"] > args.most_donors:
        print(f"warning: {report['donors needed']} donors needed, a server has {args.most_donors}: "
              f"use a bigger --cell", file=sys.stderr)
    return 0


if __name__ == "__main__":
    sys.exit(main())
