#!/usr/bin/env python3
"""Compares two FasterMP census logs (`census on` in the console;
`sixm-census-*.txt` in each game's logs folder) and reports how much of the
nearby traffic both games agree on.

    python tools/census.py <log A> <log B> [--min-wanted N] [--max-wanted N]

Snapshots from the two logs are paired by wall-clock time (nearest 1-to-1
within 1 s). Within each paired snapshot, vehicles are restricted to those
inside both players' 150 m circles, then tallied overall and broken down by
moving/parked and police/variant (a version differing from the model's
default) versus ordinary.
"""
import argparse
import bisect
import math
import statistics
import sys
from collections import Counter, defaultdict
from dataclasses import dataclass, field

RADIUS_M = 150.0
MAX_PAIR_GAP_MS = 1000
MOVING_SPEED_MPS = 0.35

# Observed police (model, kit) and (model, preset) pairs from vehicle_looks.rs.
KNOWN_POLICE_KITS = {
    ("ab8a9425d879b1c4", "3eb95635"),  # Montagne
    ("bf0a70c52349c98f", "e94c8542"),  # Stanier G2
    ("006fb8715d528cae", "d5b0c1fb"),  # Buffalo
    ("e72c86983fef4c16", "5542604e"),  # Lowline
}
KNOWN_POLICE_PRESETS = {
    ("ab8a9425d879b1c4", "b6213fb3"),  # Montagne
    ("bf0a70c52349c98f", "8bde041c"),  # Stanier G2
    ("006fb8715d528cae", "845c4327"),  # Buffalo
    ("e72c86983fef4c16", "25a217e7"),  # Lowline
}

DEFAULT_PRESETS = {None, "00000000", "ffffffff"}


@dataclass
class Vehicle:
    shared_id: int | None
    role: str
    src: str
    model: str
    preset: str | None
    kit: str | None
    pos: tuple[float, float, float]
    speed: float
    has_driver: bool
    cop_driver: bool
    origin: str


@dataclass
class Snapshot:
    wall_ms: int
    player: int
    pos: tuple[float, float, float]
    pop_src: int
    wanted: int
    pool_ok: bool
    peds: dict[str, int] = field(default_factory=dict)
    vehicles: list[Vehicle] = field(default_factory=list)


def vec(text: str) -> tuple[float, float, float]:
    x, y, z = (float(v) for v in text.split(","))
    return (x, y, z)


def dist(a: tuple[float, float, float], b: tuple[float, float, float]) -> float:
    return math.sqrt(sum((x - y) ** 2 for x, y in zip(a, b)))


def parse_opt_hex(val: str | None) -> str | None:
    if val is None or val == "none":
        return None
    return val.lower()


def parse_lines(lines):
    head: dict[str, str] = {}
    snapshots: list[Snapshot] = []
    current: Snapshot | None = None

    for raw in lines:
        parts = raw.strip().split(" ")
        if len(parts) < 2 or not parts[0].isdigit():
            continue
        wall_ms = int(parts[0])
        kind = parts[1]
        fields: dict[str, str] = {}
        for word in parts[2:]:
            key, eq, value = word.partition("=")
            if eq:
                fields[key] = value

        if kind == "start":
            head = fields
        elif kind == "snap":
            if "pos" not in fields:
                continue
            current = Snapshot(
                wall_ms=wall_ms,
                player=int(fields.get("player", "0")),
                pos=vec(fields["pos"]),
                pop_src=int(fields.get("pop_src", "0")),
                wanted=int(fields.get("wanted", "0")),
                pool_ok=fields.get("pool_ok", "1") == "1",
            )
            snapshots.append(current)
        elif kind == "peds":
            if current is not None and current.wall_ms == wall_ms:
                current.peds = {k: int(v) for k, v in fields.items() if v.isdigit()}
        elif kind == "veh":
            if current is None or current.wall_ms != wall_ms or "pos" not in fields:
                continue
            raw_id = fields.get("id", "local")
            shared_id = int(raw_id) if raw_id.isdigit() else None
            current.vehicles.append(
                Vehicle(
                    shared_id=shared_id,
                    role=fields.get("role", "local"),
                    src=fields.get("src", "local"),
                    model=fields.get("model", "0").lower(),
                    preset=parse_opt_hex(fields.get("preset")),
                    kit=parse_opt_hex(fields.get("kit")),
                    pos=vec(fields["pos"]),
                    speed=float(fields.get("spd", "0")),
                    has_driver=fields.get("drv", "0") == "1",
                    cop_driver=fields.get("cop", "0") == "1",
                    origin=fields.get("origin", "unknown"),
                )
            )
    return head, snapshots


def parse(path: str):
    with open(path, encoding="utf-8", errors="replace") as f:
        return parse_lines(f)


def pair_snapshots(
    snaps_a: list[Snapshot],
    snaps_b: list[Snapshot],
    max_gap_ms: int = MAX_PAIR_GAP_MS,
) -> list[tuple[Snapshot, Snapshot, int]]:
    """Pairs snapshots 1-to-1 by nearest wall-clock time within `max_gap_ms`."""
    valid_a = sorted((s for s in snaps_a if s.pool_ok), key=lambda s: s.wall_ms)
    valid_b = sorted((s for s in snaps_b if s.pool_ok), key=lambda s: s.wall_ms)
    times_b = [s.wall_ms for s in valid_b]

    candidates: list[tuple[int, int, int]] = []
    for i, sa in enumerate(valid_a):
        lo = bisect.bisect_left(times_b, sa.wall_ms - max_gap_ms)
        hi = bisect.bisect_right(times_b, sa.wall_ms + max_gap_ms)
        for j in range(lo, hi):
            gap = abs(sa.wall_ms - valid_b[j].wall_ms)
            candidates.append((gap, i, j))

    candidates.sort()
    used_a: set[int] = set()
    used_b: set[int] = set()
    chosen: list[tuple[int, int, int]] = []
    for gap, i, j in candidates:
        if i in used_a or j in used_b:
            continue
        used_a.add(i)
        used_b.add(j)
        chosen.append((i, j, gap))

    chosen.sort()
    return [(valid_a[i], valid_b[j], gap) for i, j, gap in chosen]


def infer_default_kits(snapshots: list[Snapshot]) -> dict[str, str]:
    """Infers each model's default (civilian) kit from non-cop, default-preset cars."""
    counts: dict[str, Counter[str]] = defaultdict(Counter)
    fallback: dict[str, Counter[str]] = defaultdict(Counter)
    for snap in snapshots:
        for v in snap.vehicles:
            if v.kit is None or v.kit in ("00000000", "ffffffff"):
                continue
            if (v.model, v.kit) in KNOWN_POLICE_KITS:
                continue
            fallback[v.model][v.kit] += 1
            if v.preset in DEFAULT_PRESETS and not v.cop_driver:
                counts[v.model][v.kit] += 1
    defaults: dict[str, str] = {}
    for model in set(counts) | set(fallback):
        c = counts[model] if counts[model] else fallback[model]
        if c:
            defaults[model] = c.most_common(1)[0][0]
    return defaults


def is_moving(v: Vehicle) -> bool:
    return v.has_driver or v.speed > MOVING_SPEED_MPS


def is_variant(v: Vehicle, default_kits: dict[str, str]) -> bool:
    """True when a vehicle's version (preset/kit) differs from its model's default."""
    if v.kit is not None and (v.model, v.kit) in KNOWN_POLICE_KITS:
        return True
    if v.preset is not None and (v.model, v.preset) in KNOWN_POLICE_PRESETS:
        return True
    if v.preset not in DEFAULT_PRESETS:
        return True
    default_kit = default_kits.get(v.model)
    if (
        default_kit is not None
        and v.kit is not None
        and v.kit not in ("00000000", "ffffffff")
        and v.kit != default_kit
    ):
        return True
    return False


def version_matches(a: Vehicle, b: Vehicle) -> bool:
    return a.preset == b.preset and a.kit == b.kit


def kit_matches(a: Vehicle, b: Vehicle) -> bool:
    return a.kit == b.kit


@dataclass
class Tally:
    both: int = 0
    same_model: int = 0
    same_version: int = 0
    same_kit: int = 0
    only_a_local: int = 0
    only_b_local: int = 0
    only_a_shared: int = 0
    only_b_shared: int = 0
    pos_diffs: list[float] = field(default_factory=list)

    @property
    def only_local(self) -> int:
        return self.only_a_local + self.only_b_local

    @property
    def only_shared(self) -> int:
        return self.only_a_shared + self.only_b_shared

    @property
    def only_one(self) -> int:
        return self.only_local + self.only_shared

    @property
    def total(self) -> int:
        return self.both + self.only_one


def in_both_circles(
    pos: tuple[float, float, float],
    pos_a: tuple[float, float, float],
    pos_b: tuple[float, float, float],
    radius: float = RADIUS_M,
) -> bool:
    return dist(pos, pos_a) <= radius and dist(pos, pos_b) <= radius


@dataclass
class Comparison:
    pairs: int
    gaps_ms: list[int]
    player_dists: list[float]
    buckets: dict[str, Tally]
    unmatched_origins: dict[str, Counter[str]]
    version_mismatches: Counter[tuple[str, str, str, str, str, str]]
    model_mismatches: Counter[tuple[str, str]]
    cop_driven: Tally
    ped_summary: dict[str, list[int]]


def compare(
    pairs: list[tuple[Snapshot, Snapshot, int]],
    default_kits: dict[str, str],
    radius: float = RADIUS_M,
) -> Comparison:
    buckets: dict[str, Tally] = defaultdict(Tally)
    unmatched_origins: dict[str, Counter[str]] = defaultdict(Counter)
    version_mismatches: Counter[tuple[str, str, str, str, str, str]] = Counter()
    model_mismatches: Counter[tuple[str, str]] = Counter()
    cop_driven = Tally()
    gaps_ms: list[int] = []
    player_dists: list[float] = []
    ped_summary: dict[str, list[int]] = defaultdict(list)

    def keys_for(moving: bool, variant: bool) -> list[str]:
        m_key = "moving" if moving else "parked"
        v_key = "police/variant" if variant else "ordinary"
        return ["all", m_key, v_key, f"{m_key} + {v_key}"]

    for sa, sb, gap in pairs:
        gaps_ms.append(gap)
        player_dists.append(dist(sa.pos, sb.pos))
        for side, snap in (("A", sa), ("B", sb)):
            for k, val in snap.peds.items():
                ped_summary[f"{side}.{k}"].append(val)

        cars_a = [v for v in sa.vehicles if in_both_circles(v.pos, sa.pos, sb.pos, radius)]
        cars_b = [v for v in sb.vehicles if in_both_circles(v.pos, sa.pos, sb.pos, radius)]

        shared_a: dict[int, Vehicle] = {}
        shared_b: dict[int, Vehicle] = {}
        local_a: list[Vehicle] = []
        local_b: list[Vehicle] = []

        for v in cars_a:
            if v.shared_id is None:
                local_a.append(v)
            elif v.shared_id not in shared_a:
                shared_a[v.shared_id] = v
            else:
                local_a.append(v)

        for v in cars_b:
            if v.shared_id is None:
                local_b.append(v)
            elif v.shared_id not in shared_b:
                shared_b[v.shared_id] = v
            else:
                local_b.append(v)

        all_ids = set(shared_a) | set(shared_b)
        for oid in all_ids:
            va = shared_a.get(oid)
            vb = shared_b.get(oid)
            if va is not None and vb is not None:
                moving = is_moving(va) or is_moving(vb)
                variant = is_variant(va, default_kits) or is_variant(vb, default_kits)
                sm = va.model == vb.model
                sv = sm and version_matches(va, vb)
                sk = sm and kit_matches(va, vb)
                d = dist(va.pos, vb.pos)
                targets = [buckets[k] for k in keys_for(moving, variant)]
                if va.cop_driver or vb.cop_driver:
                    targets.append(cop_driven)
                for t in targets:
                    t.both += 1
                    t.pos_diffs.append(d)
                    if sm:
                        t.same_model += 1
                    if sv:
                        t.same_version += 1
                    if sk:
                        t.same_kit += 1
                if not sm:
                    model_mismatches[(va.model, vb.model)] += 1
                elif not sv:
                    version_mismatches[
                        (
                            va.model,
                            va.preset or "none",
                            va.kit or "none",
                            vb.preset or "none",
                            vb.kit or "none",
                            f"{va.role}/{vb.role}",
                        )
                    ] += 1
            elif va is not None:
                moving = is_moving(va)
                variant = is_variant(va, default_kits)
                targets = [buckets[k] for k in keys_for(moving, variant)]
                if va.cop_driver:
                    targets.append(cop_driven)
                for t in targets:
                    t.only_a_shared += 1
                unmatched_origins["A shared-only"][f"{va.role}/{va.src}/{va.origin}"] += 1
            elif vb is not None:
                moving = is_moving(vb)
                variant = is_variant(vb, default_kits)
                targets = [buckets[k] for k in keys_for(moving, variant)]
                if vb.cop_driver:
                    targets.append(cop_driven)
                for t in targets:
                    t.only_b_shared += 1
                unmatched_origins["B shared-only"][f"{vb.role}/{vb.src}/{vb.origin}"] += 1

        for va in local_a:
            moving = is_moving(va)
            variant = is_variant(va, default_kits)
            targets = [buckets[k] for k in keys_for(moving, variant)]
            if va.cop_driver:
                targets.append(cop_driven)
            for t in targets:
                t.only_a_local += 1
            unmatched_origins["A local"][f"{va.src}/{va.origin}"] += 1

        for vb in local_b:
            moving = is_moving(vb)
            variant = is_variant(vb, default_kits)
            targets = [buckets[k] for k in keys_for(moving, variant)]
            if vb.cop_driver:
                targets.append(cop_driven)
            for t in targets:
                t.only_b_local += 1
            unmatched_origins["B local"][f"{vb.src}/{vb.origin}"] += 1

    return Comparison(
        pairs=len(pairs),
        gaps_ms=gaps_ms,
        player_dists=player_dists,
        buckets=buckets,
        unmatched_origins=unmatched_origins,
        version_mismatches=version_mismatches,
        model_mismatches=model_mismatches,
        cop_driven=cop_driven,
        ped_summary=ped_summary,
    )


def pct(part: int, whole: int) -> str:
    if whole == 0:
        return "0.0%"
    return f"{100.0 * part / whole:.1f}%"


def format_tally(label: str, t: Tally) -> list[str]:
    if t.total == 0:
        return [f"  {label}: 0 car-observations"]
    pos_note = ""
    if t.pos_diffs:
        pos_note = f", pos gap mean={statistics.fmean(t.pos_diffs):.2f} m max={max(t.pos_diffs):.2f} m"
    lines = [
        f"  {label} (total {t.total}):",
        f"    both games (same shared id): {t.both} ({pct(t.both, t.total)}){pos_note}",
        f"      same model:                {t.same_model}/{t.both} ({pct(t.same_model, t.both)} of matched, {pct(t.same_model, t.total)} of total)",
        f"      same version (preset+kit): {t.same_version}/{t.both} ({pct(t.same_version, t.both)} of matched, {pct(t.same_version, t.total)} of total)",
    ]
    if t.same_kit != t.same_version:
        lines.append(
            f"      same kit (ignoring preset):{t.same_kit}/{t.both} ({pct(t.same_kit, t.both)} of matched)"
        )
    lines.append(
        f"    only one game:               {t.only_one} ({pct(t.only_one, t.total)})"
    )
    lines.append(
        f"      local (no shared id):      {t.only_local} ({pct(t.only_local, t.total)}) [A:{t.only_a_local}, B:{t.only_b_local}]"
    )
    lines.append(
        f"      shared id missing in other:{t.only_shared} ({pct(t.only_shared, t.total)}) [A-only:{t.only_a_shared}, B-only:{t.only_b_shared}]"
    )
    return lines


def format_report(
    path_a: str,
    path_b: str,
    head_a: dict[str, str],
    head_b: dict[str, str],
    snaps_a: list[Snapshot],
    snaps_b: list[Snapshot],
    comp: Comparison,
) -> str:
    out: list[str] = []
    out.append(f"== census comparison")
    out.append(
        f"A: {path_a} (build {head_a.get('build', '?')}, {len(snaps_a)} snaps, "
        f"{sum(1 for s in snaps_a if not s.pool_ok)} pool_err)"
    )
    out.append(
        f"B: {path_b} (build {head_b.get('build', '?')}, {len(snaps_b)} snaps, "
        f"{sum(1 for s in snaps_b if not s.pool_ok)} pool_err)"
    )
    if comp.pairs == 0:
        out.append("no paired snapshots within 1000 ms")
        return "\n".join(out)

    out.append(
        f"paired snapshots: {comp.pairs} (time gap mean={statistics.fmean(comp.gaps_ms):.0f} ms "
        f"max={max(comp.gaps_ms)} ms; players apart mean={statistics.fmean(comp.player_dists):.1f} m "
        f"max={max(comp.player_dists):.1f} m)"
    )

    if comp.ped_summary:
        ped_parts = []
        for side in ("A", "B"):
            of = comp.ped_summary.get(f"{side}.own_foot")
            cf = comp.ped_summary.get(f"{side}.copy_foot")
            od = comp.ped_summary.get(f"{side}.own_drv")
            cd = comp.ped_summary.get(f"{side}.copy_drv")
            if of is not None and cf is not None:
                ped_parts.append(
                    f"{side} foot own={statistics.fmean(of):.1f} copy={statistics.fmean(cf):.1f} "
                    f"drv own={statistics.fmean(od):.1f} copy={statistics.fmean(cd):.1f}"
                )
        if ped_parts:
            out.append("peds (mean per snap): " + "; ".join(ped_parts))

    out.append("\n-- overall")
    out.extend(format_tally("all cars", comp.buckets["all"]))

    out.append("\n-- by motion")
    out.extend(format_tally("moving (driver or spd>0.35)", comp.buckets["moving"]))
    out.extend(format_tally("parked (empty, still)", comp.buckets["parked"]))

    out.append("\n-- by version (police/variant vs ordinary)")
    out.extend(format_tally("police/variant (non-default version)", comp.buckets["police/variant"]))
    out.extend(format_tally("ordinary (default version)", comp.buckets["ordinary"]))
    if comp.cop_driven.total > 0:
        out.extend(format_tally("cop-driven (law relationship group)", comp.cop_driven))

    out.append("\n-- cross breakdown")
    for key in (
        "moving + police/variant",
        "parked + police/variant",
        "moving + ordinary",
        "parked + ordinary",
    ):
        t = comp.buckets[key]
        if t.total > 0:
            out.extend(format_tally(key, t))

    if comp.version_mismatches:
        out.append("\n-- top version mismatches (same shared id + model)")
        for (model, pa, ka, pb, kb, roles), n in comp.version_mismatches.most_common(10):
            out.append(
                f"  x{n} model={model} roles={roles} A(preset={pa},kit={ka}) vs B(preset={pb},kit={kb})"
            )

    if comp.model_mismatches:
        out.append("\n-- model mismatches (same shared id)")
        for (ma, mb), n in comp.model_mismatches.most_common(10):
            out.append(f"  x{n} A={ma} vs B={mb}")

    if comp.unmatched_origins:
        out.append("\n-- unmatched cars by origin")
        for label in ("A local", "B local", "A shared-only", "B shared-only"):
            c = comp.unmatched_origins.get(label)
            if c:
                top = ", ".join(f"{k} x{n}" for k, n in c.most_common(8))
                out.append(f"  {label}: {top}")

    return "\n".join(out)


def filter_pairs_by_wanted(
    pairs: list[tuple[Snapshot, Snapshot, int]],
    min_wanted: int | None,
    max_wanted: int | None,
) -> list[tuple[Snapshot, Snapshot, int]]:
    out = []
    for sa, sb, gap in pairs:
        w = max(sa.wanted, sb.wanted)
        if min_wanted is not None and w < min_wanted:
            continue
        if max_wanted is not None and w > max_wanted:
            continue
        out.append((sa, sb, gap))
    return out


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description="Compare two FasterMP census logs.")
    ap.add_argument("log_a", help="First game's sixm-census-*.txt")
    ap.add_argument("log_b", help="Second game's sixm-census-*.txt")
    ap.add_argument("--min-wanted", type=int, default=None, help="Only pairs with max(wanted) >= N")
    ap.add_argument("--max-wanted", type=int, default=None, help="Only pairs with max(wanted) <= N")
    ap.add_argument("--max-gap-ms", type=int, default=MAX_PAIR_GAP_MS, help="Max snapshot pairing gap in ms")
    args = ap.parse_args(argv)

    head_a, snaps_a = parse(args.log_a)
    head_b, snaps_b = parse(args.log_b)
    default_kits = infer_default_kits(snaps_a + snaps_b)
    pairs = pair_snapshots(snaps_a, snaps_b, max_gap_ms=args.max_gap_ms)
    pairs = filter_pairs_by_wanted(pairs, args.min_wanted, args.max_wanted)
    comp = compare(pairs, default_kits)
    print(format_report(args.log_a, args.log_b, head_a, head_b, snaps_a, snaps_b, comp))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
