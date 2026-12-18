#!/usr/bin/env python3
"""Compares two FasterMP census logs (`census on` in the console;
`sixm-census-*.txt` in each game's logs folder) and reports how much of the
nearby traffic both games agree on.

    python tools/census.py <log A> <log B> [--radius M] [--max-player-dist M]
        [--min-wanted N] [--max-wanted N] [--max-gap-ms MS]

Snapshots from the two logs are paired by wall-clock time (nearest 1-to-1
within 1 s). Within each paired snapshot, vehicles inside the inner comparison
radius (default 120 m) of both players are looked up against the other game's
full 150 m capture list before being called missing, then tallied both as
per-observation counts (with means per snapshot) and as distinct shared cars
keyed by shared id.
"""
import argparse
import bisect
import math
import statistics
import sys
from collections import Counter, defaultdict
from dataclasses import dataclass, field

CAPTURE_RADIUS_M = 150.0
RADIUS_M = CAPTURE_RADIUS_M
COMPARE_RADIUS_M = 120.0
MAX_PAIR_GAP_MS = 1000
MOVING_SPEED_MPS = 0.35
TWIN_RADIUS_M = 3.5
DISTANCE_BANDS = ("0-55 m", "55-100 m", "100-150 m")
CAR_SUMMARY_CLASSES = (
    ("all", "all shared cars"),
    ("moving", "moving (driver or spd>0.35)"),
    ("parked", "parked (empty, still)"),
    ("police/variant", "police/variant (non-default version)"),
    ("ordinary", "ordinary (default version)"),
    ("cop-driven", "cop-driven (law relationship group)"),
)

# Police (model, kit) and (model, preset) pairs matching POLICE_BASES in
# mods/sixm/src/vehicle_looks.rs. Hashes from ACDevkit/Kerosene (MIT),
# data/vehicles.txt and data/vehicle_parts.txt; see docs/CREDITS.md.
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
    player_owner: int | None = None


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
    pieces = text.split(",")
    if len(pieces) != 3:
        raise ValueError(f"expected 3 coordinates, got {text!r}")
    x, y, z = (float(v) for v in pieces)
    if not (math.isfinite(x) and math.isfinite(y) and math.isfinite(z)):
        raise ValueError(f"non-finite coordinates: {text!r}")
    return (x, y, z)


def dist(a: tuple[float, float, float], b: tuple[float, float, float]) -> float:
    return math.sqrt(sum((x - y) ** 2 for x, y in zip(a, b)))


def distance_band(d: float) -> str:
    if d <= 55.0:
        return "0-55 m"
    if d <= 100.0:
        return "55-100 m"
    return "100-150 m"


def parse_opt_hex(val: str | None) -> str | None:
    if val is None or val == "none":
        return None
    return val.lower()


def _parse_flag(val: str) -> bool:
    if val == "1":
        return True
    if val == "0":
        return False
    raise ValueError(f"expected 0 or 1, got {val!r}")


def parse_lines(lines) -> tuple[dict[str, str], list[Snapshot], int]:
    """Parses census log lines, tolerating truncated or malformed lines."""
    head: dict[str, str] = {}
    snapshots: list[Snapshot] = []
    current: Snapshot | None = None
    bad_lines = 0

    for raw in lines:
        stripped = raw.strip()
        if not stripped:
            continue
        parts = stripped.split()
        if len(parts) < 2 or not parts[0].isdigit():
            bad_lines += 1
            continue
        wall_ms = int(parts[0])
        kind = parts[1]
        fields: dict[str, str] = {}
        malformed = False
        for word in parts[2:]:
            key, eq, value = word.partition("=")
            if not eq or not key or not value:
                malformed = True
                break
            fields[key] = value
        if malformed:
            bad_lines += 1
            if kind == "snap":
                current = None
            continue

        if kind == "start":
            head = fields
        elif kind == "snap":
            try:
                if "pos" not in fields:
                    raise ValueError("missing pos")
                snap = Snapshot(
                    wall_ms=wall_ms,
                    player=int(fields.get("player", "0")),
                    pos=vec(fields["pos"]),
                    pop_src=int(fields.get("pop_src", "0")),
                    wanted=int(fields.get("wanted", "0")),
                    pool_ok=_parse_flag(fields.get("pool_ok", "1")),
                )
            except ValueError:
                bad_lines += 1
                current = None
                continue
            current = snap
            snapshots.append(current)
        elif kind == "peds":
            if current is None or current.wall_ms != wall_ms:
                bad_lines += 1
                continue
            try:
                peds = {k: int(v) for k, v in fields.items()}
                if any(v < 0 for v in peds.values()):
                    raise ValueError("negative ped count")
            except ValueError:
                bad_lines += 1
                continue
            current.peds = peds
        elif kind == "veh":
            if (
                current is None
                or current.wall_ms != wall_ms
                or "pos" not in fields
                or "model" not in fields
            ):
                bad_lines += 1
                continue
            try:
                raw_id = fields.get("id", "local")
                if raw_id == "local":
                    shared_id = None
                elif raw_id.isdigit():
                    shared_id = int(raw_id)
                else:
                    raise ValueError(f"bad id: {raw_id!r}")
                speed = float(fields.get("spd", "0"))
                if not math.isfinite(speed):
                    raise ValueError("non-finite speed")
                raw_owner = fields.get("owner")
                if raw_owner is None:
                    player_owner = None
                elif raw_owner.isdigit():
                    player_owner = int(raw_owner)
                else:
                    raise ValueError(f"bad owner: {raw_owner!r}")
                veh = Vehicle(
                    shared_id=shared_id,
                    role=fields.get("role", "local"),
                    src=fields.get("src", "local"),
                    model=fields["model"].lower(),
                    preset=parse_opt_hex(fields.get("preset")),
                    kit=parse_opt_hex(fields.get("kit")),
                    pos=vec(fields["pos"]),
                    speed=speed,
                    has_driver=_parse_flag(fields.get("drv", "0")),
                    cop_driver=_parse_flag(fields.get("cop", "0")),
                    origin=fields.get("origin", "unknown"),
                    player_owner=player_owner,
                )
            except ValueError:
                bad_lines += 1
                continue
            current.vehicles.append(veh)
        else:
            bad_lines += 1
    return head, snapshots, bad_lines


def parse(path: str) -> tuple[dict[str, str], list[Snapshot], int]:
    with open(path, encoding="utf-8", errors="replace") as f:
        return parse_lines(f)


def pair_snapshots(
    snaps_a: list[Snapshot],
    snaps_b: list[Snapshot],
    max_gap_ms: int = MAX_PAIR_GAP_MS,
) -> list[tuple[Snapshot, Snapshot, int]]:
    """Pairs valid (`pool_ok`) snapshots 1-to-1 by nearest wall-clock time within `max_gap_ms`."""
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


def filter_pairs_by_player_dist(
    pairs: list[tuple[Snapshot, Snapshot, int]],
    max_player_dist: float | None,
) -> tuple[list[tuple[Snapshot, Snapshot, int]], int]:
    """Drops pairs where the two players are farther than `max_player_dist` m apart."""
    if max_player_dist is None:
        return list(pairs), 0
    kept = []
    dropped = 0
    for sa, sb, gap in pairs:
        if dist(sa.pos, sb.pos) <= max_player_dist:
            kept.append((sa, sb, gap))
        else:
            dropped += 1
    return kept, dropped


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


def infer_default_kits(snapshots: list[Snapshot]) -> dict[str, str]:
    """Infers each model's default (civilian) kit from valid (`pool_ok`) snapshots."""
    counts: dict[str, Counter[str]] = defaultdict(Counter)
    fallback: dict[str, Counter[str]] = defaultdict(Counter)
    for snap in snapshots:
        if not snap.pool_ok:
            continue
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


def version_read(v: Vehicle) -> bool:
    return v.preset is not None and v.kit is not None


def kit_read(v: Vehicle) -> bool:
    return v.kit is not None


def version_matches(a: Vehicle, b: Vehicle) -> bool:
    return version_read(a) and version_read(b) and a.preset == b.preset and a.kit == b.kit


def kit_matches(a: Vehicle, b: Vehicle) -> bool:
    return kit_read(a) and kit_read(b) and a.kit == b.kit


@dataclass
class Tally:
    both: int = 0
    same_model: int = 0
    version_comparable: int = 0
    same_version: int = 0
    version_both_unread: int = 0
    version_one_unread: int = 0
    kit_comparable: int = 0
    same_kit: int = 0
    kit_both_unread: int = 0
    kit_one_unread: int = 0
    unshared_twin: int = 0
    only_a_local: int = 0
    only_b_local: int = 0
    only_a_shared: int = 0
    only_b_shared: int = 0
    pos_diffs: list[float] = field(default_factory=list)
    only_one_bands: Counter[str] = field(default_factory=Counter)

    @property
    def only_local(self) -> int:
        return self.only_a_local + self.only_b_local

    @property
    def only_shared(self) -> int:
        return self.only_a_shared + self.only_b_shared

    @property
    def only_a(self) -> int:
        return self.only_a_local + self.only_a_shared

    @property
    def only_b(self) -> int:
        return self.only_b_local + self.only_b_shared

    @property
    def only_one(self) -> int:
        return self.only_local + self.only_shared

    @property
    def total(self) -> int:
        return self.both + self.unshared_twin + self.only_one


@dataclass
class _CarState:
    seen_both: bool = False
    seen_a_only: bool = False
    seen_b_only: bool = False
    model_mismatch: bool = False
    version_comparable_obs: int = 0
    same_version_obs: int = 0
    version_both_unread_obs: int = 0
    version_one_unread_obs: int = 0
    kit_comparable_obs: int = 0
    same_kit_obs: int = 0
    kit_one_unread_obs: int = 0


@dataclass
class CarSummary:
    seen: int = 0
    both: int = 0
    only_a: int = 0
    only_b: int = 0
    same_model: int = 0
    version_comparable: int = 0
    same_version: int = 0
    partial_version: int = 0
    version_both_unread: int = 0
    version_one_unread: int = 0
    kit_comparable: int = 0
    same_kit: int = 0

    @property
    def only_one(self) -> int:
        return self.seen - self.both


def _summarize_cars(states: dict[int, _CarState]) -> CarSummary:
    summary = CarSummary(seen=len(states))
    for st in states.values():
        if not st.seen_both:
            if st.seen_a_only and not st.seen_b_only:
                summary.only_a += 1
            elif st.seen_b_only and not st.seen_a_only:
                summary.only_b += 1
            continue
        summary.both += 1
        if st.model_mismatch:
            continue
        summary.same_model += 1
        if st.version_comparable_obs > 0:
            summary.version_comparable += 1
            if st.same_version_obs == st.version_comparable_obs and st.version_one_unread_obs == 0:
                summary.same_version += 1
            elif st.same_version_obs > 0:
                summary.partial_version += 1
        elif st.version_one_unread_obs > 0:
            summary.version_one_unread += 1
        elif st.version_both_unread_obs > 0:
            summary.version_both_unread += 1
        if st.kit_comparable_obs > 0:
            summary.kit_comparable += 1
            if st.same_kit_obs == st.kit_comparable_obs and st.kit_one_unread_obs == 0:
                summary.same_kit += 1
    return summary


def in_both_circles(
    pos: tuple[float, float, float],
    pos_a: tuple[float, float, float],
    pos_b: tuple[float, float, float],
    radius: float = COMPARE_RADIUS_M,
) -> bool:
    return dist(pos, pos_a) <= radius and dist(pos, pos_b) <= radius


def _greedy_same_model_pairs(
    list_a: list[Vehicle],
    list_b: list[Vehicle],
    max_dist: float = TWIN_RADIUS_M,
) -> list[tuple[int, int, float]]:
    candidates: list[tuple[float, int, int]] = []
    for i, va in enumerate(list_a):
        for j, vb in enumerate(list_b):
            if va.model != vb.model:
                continue
            d = dist(va.pos, vb.pos)
            if d <= max_dist:
                candidates.append((d, i, j))
    candidates.sort()
    used_a: set[int] = set()
    used_b: set[int] = set()
    matched: list[tuple[int, int, float]] = []
    for d, i, j in candidates:
        if i in used_a or j in used_b:
            continue
        used_a.add(i)
        used_b.add(j)
        matched.append((i, j, d))
    return matched


def _record_matched(
    targets: list[Tally],
    va: Vehicle,
    vb: Vehicle,
    version_mismatches: Counter[tuple[str, str, str, str, str, str]] | None,
    model_mismatches: Counter[tuple[str, str]] | None,
) -> tuple[bool, str, bool, str, bool]:
    sm = va.model == vb.model
    d = dist(va.pos, vb.pos)

    v_state = "model_mismatch"
    sv = False
    k_state = "model_mismatch"
    sk = False

    if sm:
        ra, rb = version_read(va), version_read(vb)
        if ra and rb:
            v_state = "comparable"
            sv = version_matches(va, vb)
        elif not ra and not rb:
            v_state = "both_unread"
        else:
            v_state = "one_unread"

        ka, kb = kit_read(va), kit_read(vb)
        if ka and kb:
            k_state = "comparable"
            sk = kit_matches(va, vb)
        elif not ka and not kb:
            k_state = "both_unread"
        else:
            k_state = "one_unread"

    for t in targets:
        t.both += 1
        t.pos_diffs.append(d)
        if sm:
            t.same_model += 1
            if v_state == "comparable":
                t.version_comparable += 1
                if sv:
                    t.same_version += 1
            elif v_state == "both_unread":
                t.version_both_unread += 1
            elif v_state == "one_unread":
                t.version_one_unread += 1

            if k_state == "comparable":
                t.kit_comparable += 1
                if sk:
                    t.same_kit += 1
            elif k_state == "both_unread":
                t.kit_both_unread += 1
            elif k_state == "one_unread":
                t.kit_one_unread += 1

    if not sm:
        if model_mismatches is not None:
            model_mismatches[(va.model, vb.model)] += 1
    elif (v_state == "comparable" and not sv) or v_state == "one_unread":
        if version_mismatches is not None:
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

    return sm, v_state, sv, k_state, sk


@dataclass
class Comparison:
    pairs: int
    radius: float
    gaps_ms: list[int]
    player_dists: list[float]
    buckets: dict[str, Tally]
    car_summaries: dict[str, CarSummary]
    player_vehicles: Tally
    dup_shared_a: int
    dup_shared_b: int
    only_one_bands: dict[str, Counter[str]]
    unmatched_origins: dict[str, Counter[str]]
    version_mismatches: Counter[tuple[str, str, str, str, str, str]]
    model_mismatches: Counter[tuple[str, str]]
    cop_driven: Tally
    ped_summary: dict[str, list[int]]


def compare(
    pairs: list[tuple[Snapshot, Snapshot, int]],
    default_kits: dict[str, str],
    radius: float = COMPARE_RADIUS_M,
) -> Comparison:
    buckets: dict[str, Tally] = defaultdict(Tally)
    car_states: dict[str, dict[int, _CarState]] = defaultdict(lambda: defaultdict(_CarState))
    player_vehicles = Tally()
    dup_shared_a = 0
    dup_shared_b = 0
    only_one_bands: dict[str, Counter[str]] = defaultdict(Counter)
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

    def car_classes_for(moving: bool, variant: bool, cop: bool) -> list[str]:
        m_key = "moving" if moving else "parked"
        v_key = "police/variant" if variant else "ordinary"
        out = ["all", m_key, v_key]
        if cop:
            out.append("cop-driven")
        return out

    for sa, sb, gap in pairs:
        gaps_ms.append(gap)
        player_dists.append(dist(sa.pos, sb.pos))
        for side, snap in (("A", sa), ("B", sb)):
            for k, val in snap.peds.items():
                ped_summary[f"{side}.{k}"].append(val)

        def in_inner(pos: tuple[float, float, float]) -> bool:
            return in_both_circles(pos, sa.pos, sb.pos, radius)

        # Build lookup tables over each game's FULL capture list so a car near
        # the comparison boundary is checked against the other game's full 150 m
        # capture before being called missing.
        full_shared_a: dict[int, Vehicle] = {}
        full_shared_b: dict[int, Vehicle] = {}
        full_player_a: list[Vehicle] = []
        full_player_b: list[Vehicle] = []
        full_local_a: list[Vehicle] = []
        full_local_b: list[Vehicle] = []

        for v in sa.vehicles:
            if v.shared_id is not None:
                if v.shared_id not in full_shared_a:
                    full_shared_a[v.shared_id] = v
                elif in_inner(v.pos):
                    dup_shared_a += 1
            elif v.src == "player":
                full_player_a.append(v)
            else:
                full_local_a.append(v)

        for v in sb.vehicles:
            if v.shared_id is not None:
                if v.shared_id not in full_shared_b:
                    full_shared_b[v.shared_id] = v
                elif in_inner(v.pos):
                    dup_shared_b += 1
            elif v.src == "player":
                full_player_b.append(v)
            else:
                full_local_b.append(v)

        # 1. Player vehicles without a shared id, bucketed separately from traffic.
        used_pa: set[int] = set()
        used_pb: set[int] = set()
        claimed_la: set[int] = set()
        claimed_lb: set[int] = set()

        # First match by explicit owner id (new logs).
        pb_by_owner: dict[int, list[int]] = defaultdict(list)
        for j, vb in enumerate(full_player_b):
            if vb.player_owner is not None:
                pb_by_owner[vb.player_owner].append(j)
        for i, va in enumerate(full_player_a):
            if va.player_owner is not None and pb_by_owner.get(va.player_owner):
                j = pb_by_owner[va.player_owner].pop(0)
                used_pa.add(i)
                used_pb.add(j)
                vb = full_player_b[j]
                if in_inner(va.pos) or in_inner(vb.pos):
                    _record_matched([player_vehicles], va, vb, None, None)

        # Next match remaining src=player pairs by same model within 3.5 m.
        rem_pa_idx = [i for i in range(len(full_player_a)) if i not in used_pa]
        rem_pb_idx = [j for j in range(len(full_player_b)) if j not in used_pb]
        for pi, pj, _ in _greedy_same_model_pairs(
            [full_player_a[i] for i in rem_pa_idx],
            [full_player_b[j] for j in rem_pb_idx],
            TWIN_RADIUS_M,
        ):
            i, j = rem_pa_idx[pi], rem_pb_idx[pj]
            used_pa.add(i)
            used_pb.add(j)
            va, vb = full_player_a[i], full_player_b[j]
            if in_inner(va.pos) or in_inner(vb.pos):
                _record_matched([player_vehicles], va, vb, None, None)

        # Fallback for older logs where the owner's car was logged as src=local
        # while the other game logged role=copy src=player.
        rem_pa_idx = [i for i in range(len(full_player_a)) if i not in used_pa]
        if rem_pa_idx and full_local_b:
            for pi, lj, _ in _greedy_same_model_pairs(
                [full_player_a[i] for i in rem_pa_idx], full_local_b, TWIN_RADIUS_M
            ):
                i = rem_pa_idx[pi]
                used_pa.add(i)
                claimed_lb.add(lj)
                va, vb = full_player_a[i], full_local_b[lj]
                if in_inner(va.pos) or in_inner(vb.pos):
                    _record_matched([player_vehicles], va, vb, None, None)

        rem_pb_idx = [j for j in range(len(full_player_b)) if j not in used_pb]
        if rem_pb_idx and full_local_a:
            for li, pj, _ in _greedy_same_model_pairs(
                full_local_a, [full_player_b[j] for j in rem_pb_idx], TWIN_RADIUS_M
            ):
                j = rem_pb_idx[pj]
                claimed_la.add(li)
                used_pb.add(j)
                va, vb = full_local_a[li], full_player_b[j]
                if in_inner(va.pos) or in_inner(vb.pos):
                    _record_matched([player_vehicles], va, vb, None, None)

        for i, va in enumerate(full_player_a):
            if i not in used_pa and in_inner(va.pos):
                player_vehicles.only_a_local += 1
                player_vehicles.only_one_bands[distance_band(dist(va.pos, sa.pos))] += 1
        for j, vb in enumerate(full_player_b):
            if j not in used_pb and in_inner(vb.pos):
                player_vehicles.only_b_local += 1
                player_vehicles.only_one_bands[distance_band(dist(vb.pos, sb.pos))] += 1

        # 2. Shared-id vehicles.
        all_ids = set(full_shared_a) | set(full_shared_b)
        for oid in all_ids:
            va = full_shared_a.get(oid)
            vb = full_shared_b.get(oid)
            if va is not None and vb is not None:
                if not (in_inner(va.pos) or in_inner(vb.pos)):
                    continue
                moving = is_moving(va) or is_moving(vb)
                variant = is_variant(va, default_kits) or is_variant(vb, default_kits)
                cop = va.cop_driver or vb.cop_driver
                targets = [buckets[k] for k in keys_for(moving, variant)]
                if cop:
                    targets.append(cop_driven)
                sm, v_state, sv, k_state, sk = _record_matched(
                    targets, va, vb, version_mismatches, model_mismatches
                )
                for cls in car_classes_for(moving, variant, cop):
                    st = car_states[cls][oid]
                    st.seen_both = True
                    if not sm:
                        st.model_mismatch = True
                    else:
                        if v_state == "comparable":
                            st.version_comparable_obs += 1
                            if sv:
                                st.same_version_obs += 1
                        elif v_state == "both_unread":
                            st.version_both_unread_obs += 1
                        elif v_state == "one_unread":
                            st.version_one_unread_obs += 1
                        if k_state == "comparable":
                            st.kit_comparable_obs += 1
                            if sk:
                                st.same_kit_obs += 1
                        elif k_state == "one_unread":
                            st.kit_one_unread_obs += 1
            elif va is not None:
                if not in_inner(va.pos):
                    continue
                moving = is_moving(va)
                variant = is_variant(va, default_kits)
                cop = va.cop_driver
                band = distance_band(dist(va.pos, sa.pos))
                targets = [buckets[k] for k in keys_for(moving, variant)]
                if cop:
                    targets.append(cop_driven)
                for t in targets:
                    t.only_a_shared += 1
                    t.only_one_bands[band] += 1
                only_one_bands["A shared-only"][band] += 1
                unmatched_origins["A shared-only"][f"{va.role}/{va.src}/{va.origin}"] += 1
                for cls in car_classes_for(moving, variant, cop):
                    car_states[cls][oid].seen_a_only = True
            elif vb is not None:
                if not in_inner(vb.pos):
                    continue
                moving = is_moving(vb)
                variant = is_variant(vb, default_kits)
                cop = vb.cop_driver
                band = distance_band(dist(vb.pos, sb.pos))
                targets = [buckets[k] for k in keys_for(moving, variant)]
                if cop:
                    targets.append(cop_driven)
                for t in targets:
                    t.only_b_shared += 1
                    t.only_one_bands[band] += 1
                only_one_bands["B shared-only"][band] += 1
                unmatched_origins["B shared-only"][f"{vb.role}/{vb.src}/{vb.origin}"] += 1
                for cls in car_classes_for(moving, variant, cop):
                    car_states[cls][oid].seen_b_only = True

        # 3. Unshared non-player vehicles: separate same-model twins within 3.5 m
        # ("same car, spawned by both games") from cars truly in one game only.
        rem_la = [v for i, v in enumerate(full_local_a) if i not in claimed_la]
        rem_lb = [v for j, v in enumerate(full_local_b) if j not in claimed_lb]
        twin_pairs = _greedy_same_model_pairs(rem_la, rem_lb, TWIN_RADIUS_M)
        twinned_a: set[int] = set()
        twinned_b: set[int] = set()
        for ia, ib, _ in twin_pairs:
            twinned_a.add(ia)
            twinned_b.add(ib)
            va, vb = rem_la[ia], rem_lb[ib]
            if not (in_inner(va.pos) or in_inner(vb.pos)):
                continue
            moving = is_moving(va) or is_moving(vb)
            variant = is_variant(va, default_kits) or is_variant(vb, default_kits)
            targets = [buckets[k] for k in keys_for(moving, variant)]
            if va.cop_driver or vb.cop_driver:
                targets.append(cop_driven)
            for t in targets:
                t.unshared_twin += 1
            band = distance_band(min(dist(va.pos, sa.pos), dist(vb.pos, sb.pos)))
            only_one_bands["same car, spawned by both"][band] += 1

        for i, va in enumerate(rem_la):
            if i in twinned_a or not in_inner(va.pos):
                continue
            moving = is_moving(va)
            variant = is_variant(va, default_kits)
            band = distance_band(dist(va.pos, sa.pos))
            targets = [buckets[k] for k in keys_for(moving, variant)]
            if va.cop_driver:
                targets.append(cop_driven)
            for t in targets:
                t.only_a_local += 1
                t.only_one_bands[band] += 1
            only_one_bands["A local"][band] += 1
            unmatched_origins["A local"][f"{va.src}/{va.origin}"] += 1

        for j, vb in enumerate(rem_lb):
            if j in twinned_b or not in_inner(vb.pos):
                continue
            moving = is_moving(vb)
            variant = is_variant(vb, default_kits)
            band = distance_band(dist(vb.pos, sb.pos))
            targets = [buckets[k] for k in keys_for(moving, variant)]
            if vb.cop_driver:
                targets.append(cop_driven)
            for t in targets:
                t.only_b_local += 1
                t.only_one_bands[band] += 1
            only_one_bands["B local"][band] += 1
            unmatched_origins["B local"][f"{vb.src}/{vb.origin}"] += 1

    car_summaries = {
        key: _summarize_cars(car_states[key]) for key, _ in CAR_SUMMARY_CLASSES
    }

    return Comparison(
        pairs=len(pairs),
        radius=radius,
        gaps_ms=gaps_ms,
        player_dists=player_dists,
        buckets=buckets,
        car_summaries=car_summaries,
        player_vehicles=player_vehicles,
        dup_shared_a=dup_shared_a,
        dup_shared_b=dup_shared_b,
        only_one_bands=only_one_bands,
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


def per_snap(count: int, pairs: int) -> str:
    if pairs == 0:
        return "0.0/snap"
    return f"{count / pairs:.1f}/snap"


def _format_version_line(label: str, same: int, comparable: int, both_unread: int, one_unread: int) -> str:
    notes: list[str] = []
    if both_unread:
        notes.append(f"{both_unread} both-unread not comparable")
    if one_unread:
        notes.append(f"{one_unread} one-side unread")
    suffix = f"; {', '.join(notes)}" if notes else ""
    if comparable == 0:
        return f"      {label:<27}0/0 (not comparable{suffix})"
    return f"      {label:<27}{same}/{comparable} ({pct(same, comparable)} of both-read{suffix})"


def format_tally(
    label: str,
    t: Tally,
    pairs: int = 1,
    both_label: str = "both games (same shared id)",
) -> list[str]:
    if t.total == 0:
        return [f"  {label}: 0 observations"]
    pos_note = ""
    if t.pos_diffs:
        pos_note = f", pos gap mean={statistics.fmean(t.pos_diffs):.2f} m max={max(t.pos_diffs):.2f} m"
    lines = [
        f"  {label} ({t.total} observations, {per_snap(t.total, pairs)}):",
        f"    {both_label + ':':<29}{t.both} ({pct(t.both, t.total)}, {per_snap(t.both, pairs)}){pos_note}",
    ]
    if t.both > 0:
        lines.append(
            f"      same model:                {t.same_model}/{t.both} ({pct(t.same_model, t.both)} of matched)"
        )
        lines.append(
            _format_version_line(
                "same version (preset+kit):",
                t.same_version,
                t.version_comparable,
                t.version_both_unread,
                t.version_one_unread,
            )
        )
        if t.same_kit != t.same_version or t.kit_comparable != t.version_comparable:
            lines.append(
                _format_version_line(
                    "same kit (ignoring preset):",
                    t.same_kit,
                    t.kit_comparable,
                    t.kit_both_unread,
                    t.kit_one_unread,
                )
            )
    if t.unshared_twin > 0:
        lines.append(
            f"    same car, spawned by both:   {t.unshared_twin} ({pct(t.unshared_twin, t.total)}, "
            f"{per_snap(t.unshared_twin, pairs)}) [no shared id, same model <= {TWIN_RADIUS_M:.1f} m]"
        )
    lines.append(
        f"    only one game:               {t.only_one} ({pct(t.only_one, t.total)}, "
        f"{per_snap(t.only_one, pairs)}; only A: {per_snap(t.only_a, pairs)}, only B: {per_snap(t.only_b, pairs)})"
    )
    lines.append(
        f"      local (no shared id):      {t.only_local} ({pct(t.only_local, t.total)}) "
        f"[A:{t.only_a_local} ({per_snap(t.only_a_local, pairs)}), B:{t.only_b_local} ({per_snap(t.only_b_local, pairs)})]"
    )
    lines.append(
        f"      shared id missing in other:{t.only_shared} ({pct(t.only_shared, t.total)}) "
        f"[A-only:{t.only_a_shared} ({per_snap(t.only_a_shared, pairs)}), B-only:{t.only_b_shared} ({per_snap(t.only_b_shared, pairs)})]"
    )
    return lines


def format_car_summary_line(label: str, cs: CarSummary) -> str:
    if cs.seen == 0:
        return f"  {label}: 0 distinct shared cars"
    base = (
        f"  {label}: {cs.seen} distinct shared cars; "
        f"in both games: {cs.both}/{cs.seen} ({pct(cs.both, cs.seen)})"
    )
    if cs.both == 0:
        return base
    ver_parts: list[str] = []
    if cs.version_comparable > 0:
        ver_str = f"same version {cs.same_version}/{cs.version_comparable} ({pct(cs.same_version, cs.version_comparable)} of both-read)"
        if cs.partial_version:
            ver_str += f" (+{cs.partial_version} partial)"
        ver_parts.append(ver_str)
    else:
        ver_parts.append("same version 0/0 (none both-read)")
    if cs.same_kit != cs.same_version or cs.kit_comparable != cs.version_comparable:
        if cs.kit_comparable > 0:
            ver_parts.append(
                f"same kit {cs.same_kit}/{cs.kit_comparable} ({pct(cs.same_kit, cs.kit_comparable)})"
            )
    if cs.version_both_unread:
        ver_parts.append(f"{cs.version_both_unread} both-unread")
    if cs.version_one_unread:
        ver_parts.append(f"{cs.version_one_unread} one-unread")
    return base + "; " + "; ".join(ver_parts)


def _format_band_row(label: str, counts: Counter[str]) -> str:
    total = sum(counts.values())
    parts = [f"{b}: {counts[b]} ({pct(counts[b], total)})" for b in DISTANCE_BANDS]
    return f"  {label:<28} {total:>5} | " + " | ".join(parts)


def format_report(
    path_a: str,
    path_b: str,
    head_a: dict[str, str],
    head_b: dict[str, str],
    snaps_a: list[Snapshot],
    snaps_b: list[Snapshot],
    comp: Comparison,
    bad_a: int = 0,
    bad_b: int = 0,
    dropped_player_dist: int = 0,
    max_player_dist: float | None = None,
) -> str:
    out: list[str] = []
    out.append("== census comparison")
    out.append(
        f"A: {path_a} (build {head_a.get('build', '?')}, {len(snaps_a)} snaps, "
        f"{sum(1 for s in snaps_a if not s.pool_ok)} pool_err, {bad_a} bad lines)"
    )
    out.append(
        f"B: {path_b} (build {head_b.get('build', '?')}, {len(snaps_b)} snaps, "
        f"{sum(1 for s in snaps_b if not s.pool_ok)} pool_err, {bad_b} bad lines)"
    )
    if comp.pairs == 0:
        extra = ""
        if max_player_dist is not None and dropped_player_dist:
            extra = f" ({dropped_player_dist} dropped by --max-player-dist {max_player_dist:.1f} m)"
        out.append(f"no paired snapshots within limit{extra}")
        return "\n".join(out)

    dist_note = ""
    if max_player_dist is not None:
        dist_note = f"; {dropped_player_dist} dropped > {max_player_dist:.1f} m"
    out.append(
        f"paired snapshots: {comp.pairs} (time gap mean={statistics.fmean(comp.gaps_ms):.0f} ms "
        f"max={max(comp.gaps_ms)} ms; players apart mean={statistics.fmean(comp.player_dists):.1f} m "
        f"max={max(comp.player_dists):.1f} m{dist_note})"
    )
    out.append(
        f"comparison radius: {comp.radius:.0f} m (lookup in other game's full {CAPTURE_RADIUS_M:.0f} m capture)"
    )
    if comp.dup_shared_a or comp.dup_shared_b:
        out.append(
            f"duplicate shared ids in same snapshot: A={comp.dup_shared_a}, B={comp.dup_shared_b}"
        )

    if comp.ped_summary:
        ped_parts = []
        for side in ("A", "B"):
            of = comp.ped_summary.get(f"{side}.own_foot")
            cf = comp.ped_summary.get(f"{side}.copy_foot")
            od = comp.ped_summary.get(f"{side}.own_drv")
            cd = comp.ped_summary.get(f"{side}.copy_drv")
            if of is not None and cf is not None and od is not None and cd is not None:
                ped_parts.append(
                    f"{side} foot own={statistics.fmean(of):.1f} copy={statistics.fmean(cf):.1f} "
                    f"drv own={statistics.fmean(od):.1f} copy={statistics.fmean(cd):.1f}"
                )
        if ped_parts:
            out.append("peds (mean per snap): " + "; ".join(ped_parts))

    out.append("\n-- distinct shared cars (per shared id)")
    for key, label in CAR_SUMMARY_CLASSES:
        cs = comp.car_summaries[key]
        if key == "cop-driven" and cs.seen == 0:
            continue
        out.append(format_car_summary_line(label, cs))
    out.append(
        "  (cars with no shared id are omitted: without a shared id, distinct cars cannot be counted across snapshots)"
    )

    out.append("\n-- overall (per-snapshot observations)")
    out.extend(format_tally("all cars", comp.buckets["all"], comp.pairs))

    out.append("\n-- by motion (observations)")
    out.extend(format_tally("moving (driver or spd>0.35)", comp.buckets["moving"], comp.pairs))
    out.extend(format_tally("parked (empty, still)", comp.buckets["parked"], comp.pairs))

    out.append("\n-- by version (police/variant vs ordinary, observations)")
    out.extend(
        format_tally("police/variant (non-default version)", comp.buckets["police/variant"], comp.pairs)
    )
    out.extend(format_tally("ordinary (default version)", comp.buckets["ordinary"], comp.pairs))
    if comp.cop_driven.total > 0:
        out.extend(
            format_tally("cop-driven (law relationship group)", comp.cop_driven, comp.pairs)
        )

    out.append("\n-- cross breakdown (observations)")
    for key in (
        "moving + police/variant",
        "parked + police/variant",
        "moving + ordinary",
        "parked + ordinary",
    ):
        t = comp.buckets[key]
        if t.total > 0:
            out.extend(format_tally(key, t, comp.pairs))

    if comp.player_vehicles.total > 0:
        out.append("\n-- player vehicles (no shared id, bucketed separately)")
        out.extend(
            format_tally(
                "player vehicles",
                comp.player_vehicles,
                comp.pairs,
                both_label="both games (matched player car)",
            )
        )

    if comp.buckets["all"].only_one > 0 or comp.only_one_bands.get("same car, spawned by both"):
        out.append(
            f"\n-- only-one-game observations by distance from player (judged within {comp.radius:.0f} m)"
        )
        out.append(_format_band_row("all only-one-game", comp.buckets["all"].only_one_bands))
        for label, key in (
            ("local, one game only (A)", "A local"),
            ("local, one game only (B)", "B local"),
            ("shared id missing (A-only)", "A shared-only"),
            ("shared id missing (B-only)", "B shared-only"),
        ):
            c = comp.only_one_bands.get(key)
            if c:
                out.append(_format_band_row(label, c))
        for label, bkey in (
            ("moving (only one game)", "moving"),
            ("parked (only one game)", "parked"),
            ("police/variant (only one)", "police/variant"),
        ):
            t = comp.buckets[bkey]
            if t.only_one > 0:
                out.append(_format_band_row(label, t.only_one_bands))
        twins = comp.only_one_bands.get("same car, spawned by both")
        if twins:
            out.append(_format_band_row("(same car, spawned by both)", twins))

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
        out.append("\n-- unmatched cars by origin (truly one game only)")
        for label in ("A local", "B local", "A shared-only", "B shared-only"):
            c = comp.unmatched_origins.get(label)
            if c:
                top = ", ".join(f"{k} x{n}" for k, n in c.most_common(8))
                out.append(f"  {label}: {top}")

    return "\n".join(out)


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description="Compare two FasterMP census logs.")
    ap.add_argument("log_a", help="First game's sixm-census-*.txt")
    ap.add_argument("log_b", help="Second game's sixm-census-*.txt")
    ap.add_argument(
        "--radius",
        type=float,
        default=COMPARE_RADIUS_M,
        help=f"Inner comparison radius in metres (default: {COMPARE_RADIUS_M:.0f}; lookups check the other game's full {CAPTURE_RADIUS_M:.0f} m list)",
    )
    ap.add_argument(
        "--max-player-dist",
        type=float,
        default=None,
        help="Drop paired snapshots where players are more than M metres apart",
    )
    ap.add_argument("--min-wanted", type=int, default=None, help="Only pairs with max(wanted) >= N")
    ap.add_argument("--max-wanted", type=int, default=None, help="Only pairs with max(wanted) <= N")
    ap.add_argument("--max-gap-ms", type=int, default=MAX_PAIR_GAP_MS, help="Max snapshot pairing gap in ms")
    args = ap.parse_args(argv)

    head_a, snaps_a, bad_a = parse(args.log_a)
    head_b, snaps_b, bad_b = parse(args.log_b)
    all_pairs = pair_snapshots(snaps_a, snaps_b, max_gap_ms=args.max_gap_ms)
    all_pairs, dropped_dist = filter_pairs_by_player_dist(all_pairs, args.max_player_dist)
    paired_snaps = [s for sa, sb, _ in all_pairs for s in (sa, sb)]
    default_kits = infer_default_kits(paired_snaps)
    pairs = filter_pairs_by_wanted(all_pairs, args.min_wanted, args.max_wanted)
    comp = compare(pairs, default_kits, radius=args.radius)
    print(
        format_report(
            args.log_a,
            args.log_b,
            head_a,
            head_b,
            snaps_a,
            snaps_b,
            comp,
            bad_a=bad_a,
            bad_b=bad_b,
            dropped_player_dist=dropped_dist,
            max_player_dist=args.max_player_dist,
        )
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
