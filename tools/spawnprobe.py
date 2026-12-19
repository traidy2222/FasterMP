#!/usr/bin/env python3
"""Summarises a spawn-probe log (`spawnprobe on` in the FasterMP console;
`sixm-spawnprobe-*.txt` in `%LOCALAPPDATA%\\larp\\logs`).

    python tools/spawnprobe.py <sixm-spawnprobe-*.txt>

Prints tables per site, per thread id, per (population type, source tag) pair,
per caller title offset, and per-site distance distributions from the
nearest-in-time logged player position.
"""

from __future__ import annotations

import bisect
import math
import sys
from collections import defaultdict
from dataclasses import dataclass, field
from typing import Iterable


DIST_BUCKETS = (
    ("<50m", 0.0, 50.0),
    ("50-100m", 50.0, 100.0),
    ("100-200m", 100.0, 200.0),
    ("200-400m", 200.0, 400.0),
    (">=400m", 400.0, math.inf),
)


@dataclass
class Hit:
    tick_ms: int
    site: str
    tid: int
    caller: str
    via: str | None
    ret: int | None
    refused: bool
    model: str
    pop: str
    src: str
    tag: str
    pos: tuple[float, float, float] | None


@dataclass
class Counts:
    hits: int = 0
    refused: int = 0

    def add(self, refused: bool) -> None:
        self.hits += 1
        if refused:
            self.refused += 1


@dataclass
class ParsedLog:
    head: dict[str, str] = field(default_factory=dict)
    hooks: list[dict[str, str]] = field(default_factory=list)
    players: list[tuple[int, tuple[float, float, float]]] = field(default_factory=list)
    hits: list[Hit] = field(default_factory=list)
    stop: dict[str, str] = field(default_factory=dict)
    bad_lines: int = 0


def parse_pos(text: str | None) -> tuple[float, float, float] | None:
    if not text or text == "-":
        return None
    parts = text.split(",")
    if len(parts) != 3:
        return None
    try:
        vals = (float(parts[0]), float(parts[1]), float(parts[2]))
    except ValueError:
        return None
    if not all(math.isfinite(v) for v in vals):
        return None
    return vals


def parse_lines(lines: Iterable[str]) -> ParsedLog:
    parsed = ParsedLog()
    for raw in lines:
        line = raw.strip()
        if not line:
            continue
        parts = line.split()
        if len(parts) < 2 or not parts[0].isdigit():
            parsed.bad_lines += 1
            continue
        tick_ms = int(parts[0])
        kind = parts[1]
        fields: dict[str, str] = {}
        for tok in parts[2:]:
            k, eq, v = tok.partition("=")
            if eq:
                fields[k] = v
        if kind == "start":
            parsed.head = fields
        elif kind == "hook":
            parsed.hooks.append(fields)
        elif kind == "player":
            pos = parse_pos(fields.get("pos"))
            if pos is not None:
                parsed.players.append((tick_ms, pos))
            else:
                parsed.bad_lines += 1
        elif kind == "hit":
            try:
                ret_tok = fields.get("ret", "0")
                ret_val = None if ret_tok == "?" else int(ret_tok)
                ref_tok = fields.get("refused", "0")
                if ref_tok not in ("0", "1", "?", "-"):
                    raise ValueError(ref_tok)
                hit = Hit(
                    tick_ms=tick_ms,
                    site=fields["site"],
                    tid=int(fields["tid"]),
                    caller=fields.get("caller", "ext"),
                    via=fields.get("via"),
                    ret=ret_val,
                    refused=(ref_tok == "1"),
                    model=fields.get("model", "-"),
                    pop=fields.get("pop", "-"),
                    src=fields.get("src", "-"),
                    tag=fields.get("tag", "-"),
                    pos=parse_pos(fields.get("pos")),
                )
            except (KeyError, ValueError):
                parsed.bad_lines += 1
                continue
            parsed.hits.append(hit)
        elif kind == "stop":
            parsed.stop = fields
    return parsed


def dist3(a: tuple[float, float, float], b: tuple[float, float, float]) -> float:
    return math.sqrt((a[0] - b[0]) ** 2 + (a[1] - b[1]) ** 2 + (a[2] - b[2]) ** 2)


def dist2(a: tuple[float, float, float], b: tuple[float, float, float]) -> float:
    return math.hypot(a[0] - b[0], a[1] - b[1])


def percentile(sorted_vals: list[float], q: float) -> float:
    if not sorted_vals:
        return math.nan
    idx = min(len(sorted_vals) - 1, max(0, int(q * (len(sorted_vals) - 1) + 0.5)))
    return sorted_vals[idx]


def bucket_counts(values: list[float]) -> dict[str, int]:
    counts = {label: 0 for label, _, _ in DIST_BUCKETS}
    for v in values:
        for label, lo, hi in DIST_BUCKETS:
            if lo <= v < hi:
                counts[label] += 1
                break
    return counts


@dataclass
class Summary:
    head: dict[str, str]
    stop: dict[str, str]
    hooks: list[dict[str, str]]
    bad_lines: int
    total_hits: int
    total_refused: int
    first_player: tuple[float, float, float] | None
    player_samples: int
    duration_ms: int
    by_site: dict[str, Counts]
    site_with_pos: dict[str, int]
    by_tid: dict[int, Counts]
    tid_sites: dict[int, set[str]]
    by_pop_src: dict[tuple[str, str, str], Counts]
    pop_src_models: dict[tuple[str, str, str], set[str]]
    by_caller: dict[tuple[str, str, str | None], Counts]
    dist3_by_site: dict[str, list[float]]
    dist2_by_site: dict[str, list[float]]


def nearest_player_pos(
    players: list[tuple[int, tuple[float, float, float]]],
    player_ts: list[int],
    tick_ms: int,
) -> tuple[float, float, float] | None:
    if not players:
        return None
    idx = bisect.bisect_left(player_ts, tick_ms)
    if idx == 0:
        return players[0][1]
    if idx == len(players):
        return players[-1][1]
    before_ts, before_pos = players[idx - 1]
    after_ts, after_pos = players[idx]
    if tick_ms - before_ts <= after_ts - tick_ms:
        return before_pos
    return after_pos


def summarise(parsed: ParsedLog) -> Summary:
    by_site: dict[str, Counts] = defaultdict(Counts)
    site_with_pos: dict[str, int] = defaultdict(int)
    by_tid: dict[int, Counts] = defaultdict(Counts)
    tid_sites: dict[int, set[str]] = defaultdict(set)
    by_pop_src: dict[tuple[str, str, str], Counts] = defaultdict(Counts)
    pop_src_models: dict[tuple[str, str, str], set[str]] = defaultdict(set)
    by_caller: dict[tuple[str, str, str | None], Counts] = defaultdict(Counts)
    dist3_by_site: dict[str, list[float]] = defaultdict(list)
    dist2_by_site: dict[str, list[float]] = defaultdict(list)

    players_sorted = sorted(parsed.players, key=lambda p: p[0])
    player_ts = [ts for ts, _ in players_sorted]
    first_player = players_sorted[0][1] if players_sorted else None
    max_ms = player_ts[-1] if player_ts else 0

    total_refused = 0
    for h in parsed.hits:
        if h.tick_ms > max_ms:
            max_ms = h.tick_ms
        if h.refused:
            total_refused += 1
        by_site[h.site].add(h.refused)
        by_tid[h.tid].add(h.refused)
        tid_sites[h.tid].add(h.site)
        ps_key = (h.site, h.pop, h.src)
        by_pop_src[ps_key].add(h.refused)
        if h.model != "-":
            pop_src_models[ps_key].add(h.model)
        by_caller[(h.site, h.caller, h.via)].add(h.refused)
        if h.pos is not None:
            site_with_pos[h.site] += 1
            player_pos = nearest_player_pos(players_sorted, player_ts, h.tick_ms)
            if player_pos is not None:
                dist3_by_site[h.site].append(dist3(h.pos, player_pos))
                dist2_by_site[h.site].append(dist2(h.pos, player_pos))

    for vals in dist3_by_site.values():
        vals.sort()
    for vals in dist2_by_site.values():
        vals.sort()

    return Summary(
        head=parsed.head,
        stop=parsed.stop,
        hooks=parsed.hooks,
        bad_lines=parsed.bad_lines,
        total_hits=len(parsed.hits),
        total_refused=total_refused,
        first_player=first_player,
        player_samples=len(parsed.players),
        duration_ms=max_ms,
        by_site=dict(by_site),
        site_with_pos=dict(site_with_pos),
        by_tid=dict(by_tid),
        tid_sites=dict(tid_sites),
        by_pop_src=dict(by_pop_src),
        pop_src_models=dict(pop_src_models),
        by_caller=dict(by_caller),
        dist3_by_site=dict(dist3_by_site),
        dist2_by_site=dict(dist2_by_site),
    )


def _pct_str(num: int, den: int) -> str:
    return f"{(100.0 * num / den):.1f}%" if den else "0.0%"


def format_summary(s: Summary) -> str:
    lines: list[str] = []
    build = s.head.get("build", "?")
    start_tid = s.head.get("start_tid") or s.head.get("main_tid", "?")
    dropped = s.stop.get("dropped", "?")
    lines.append(
        f"spawnprobe log: build={build} duration={s.duration_ms / 1000.0:.1f}s "
        f"hits={s.total_hits} refused={s.total_refused} ({_pct_str(s.total_refused, s.total_hits)}) "
        f"dropped={dropped} start_tid={start_tid}"
    )
    if s.bad_lines:
        lines.append(f"  skipped_malformed_lines={s.bad_lines}")
    if s.hooks:
        ok = [h["site"] for h in s.hooks if h.get("status") == "ok" and "site" in h]
        sk = [f"{h.get('site', '?')}({h.get('reason', '?')})" for h in s.hooks if h.get("status") != "ok"]
        lines.append(f"  hooked ({len(ok)}): {', '.join(ok) if ok else 'none'}")
        if sk:
            lines.append(f"  skipped ({len(sk)}): {', '.join(sk)}")
    if s.first_player is not None:
        px, py, pz = s.first_player
        lines.append(f"  first_player_pos=({px:.2f}, {py:.2f}, {pz:.2f}) samples={s.player_samples}")
    else:
        lines.append("  first_player_pos=none")

    lines.append("\n== Per site ==")
    lines.append(f"  {'site':14s} {'hits':>8s} {'refused':>8s} {'ref%':>7s} {'with_pos':>9s}")
    for site, c in sorted(s.by_site.items(), key=lambda kv: (-kv[1].hits, kv[0])):
        lines.append(
            f"  {site:14s} {c.hits:8d} {c.refused:8d} {_pct_str(c.refused, c.hits):>7s} "
            f"{s.site_with_pos.get(site, 0):9d}"
        )

    lines.append("\n== Per thread (* = thread that ran the mod's tick when logging started) ==")
    lines.append(f"  {'tid':10s} {'hits':>8s} {'refused':>8s}  sites")
    for tid, c in sorted(s.by_tid.items(), key=lambda kv: (-kv[1].hits, kv[0])):
        tag = f"{tid}*" if str(tid) == start_tid else str(tid)
        sites_list = ",".join(sorted(s.tid_sites.get(tid, set())))
        lines.append(f"  {tag:10s} {c.hits:8d} {c.refused:8d}  {sites_list}")

    lines.append("\n== Per (site, pop_type, source_tag) ==")
    lines.append(f"  {'site':14s} {'pop':>6s} {'src':>6s} {'hits':>8s} {'refused':>8s} {'ref%':>7s} {'models':>7s}")
    for (site, pop, src), c in sorted(
        s.by_pop_src.items(), key=lambda kv: (kv[0][0], -kv[1].hits, kv[0][1], kv[0][2])
    ):
        models = len(s.pop_src_models.get((site, pop, src), set()))
        lines.append(
            f"  {site:14s} {pop:>6s} {src:>6s} {c.hits:8d} {c.refused:8d} "
            f"{_pct_str(c.refused, c.hits):>7s} {models:7d}"
        )

    lines.append("\n== Per (site, caller) ==")
    lines.append(f"  {'site':14s} {'caller':>12s} {'via':>10s} {'hits':>8s} {'refused':>8s} {'ref%':>7s}")
    for (site, caller, via), c in sorted(
        s.by_caller.items(), key=lambda kv: (kv[0][0], -kv[1].hits, kv[0][1])
    ):
        via_s = via or "-"
        lines.append(
            f"  {site:14s} {caller:>12s} {via_s:>10s} {c.hits:8d} {c.refused:8d} "
            f"{_pct_str(c.refused, c.hits):>7s}"
        )

    lines.append("\n== Distance from nearest-in-time logged player position (3D / 2D metres) ==")
    if s.first_player is None:
        lines.append("  (no player position logged)")
    else:
        for site in sorted(s.by_site.keys()):
            d3 = s.dist3_by_site.get(site, [])
            d2 = s.dist2_by_site.get(site, [])
            if not d3:
                lines.append(f"  {site:14s} n=0")
                continue
            b = bucket_counts(d3)
            b_str = " ".join(f"{k}:{b[k]}" for k, _, _ in DIST_BUCKETS)
            lines.append(
                f"  {site:14s} n={len(d3)} "
                f"3D[min={d3[0]:.1f} p10={percentile(d3, 0.10):.1f} p50={percentile(d3, 0.50):.1f} "
                f"p90={percentile(d3, 0.90):.1f} p95={percentile(d3, 0.95):.1f} p99={percentile(d3, 0.99):.1f} "
                f"max={d3[-1]:.1f}] "
                f"2D[p50={percentile(d2, 0.50):.1f} p95={percentile(d2, 0.95):.1f}] "
                f"buckets[{b_str}]"
            )

    return "\n".join(lines)


def main(argv: list[str]) -> int:
    if len(argv) != 2 or argv[1] in ("-h", "--help"):
        print("usage: python tools/spawnprobe.py <sixm-spawnprobe-*.txt>", file=sys.stderr)
        return 2
    with open(argv[1], encoding="utf-8", errors="replace") as f:
        parsed = parse_lines(f)
    print(format_summary(summarise(parsed)))
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
