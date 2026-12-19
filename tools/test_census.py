import contextlib
import io
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
import census


SAMPLE_A = """\
1700000000000 start unix_ms=1700000000000 build=195 v=1
1700000002000 snap player=1 pos=0.00,0.00,0.00 pop_src=1 wanted=0 vehicles=5 pool_ok=1
1700000002000 peds own_foot=4 copy_foot=0 own_drv=2 copy_drv=0
1700000002000 veh id=10 role=own src=obj model=1111111111111111 preset=00000000 kit=aaaa0001 pos=10.00,0.00,0.00 spd=0.00 drv=0 cop=0 origin=pop4
1700000002000 veh id=11 role=own src=npc model=bf0a70c52349c98f preset=8bde041c kit=e94c8542 pos=20.00,0.00,0.00 spd=12.00 drv=1 cop=1 origin=pop6
1700000002000 veh id=12 role=own src=npc model=1111111111111111 preset=00000000 kit=aaaa0001 pos=30.00,0.00,0.00 spd=8.00 drv=1 cop=0 origin=pop6
1700000002000 veh id=local role=local src=local model=1111111111111111 preset=00000000 kit=aaaa0001 pos=40.00,0.00,0.00 spd=0.00 drv=0 cop=0 origin=pop4
1700000002000 veh id=99 role=own src=obj model=1111111111111111 preset=00000000 kit=aaaa0001 pos=-140.00,0.00,0.00 spd=0.00 drv=0 cop=0 origin=pop4
"""

SAMPLE_B = """\
1700000000050 start unix_ms=1700000000050 build=195 v=1
1700000002300 snap player=2 pos=20.00,0.00,0.00 pop_src=1 wanted=0 vehicles=3 pool_ok=1
1700000002300 peds own_foot=0 copy_foot=4 own_drv=0 copy_drv=2
1700000002300 veh id=10 role=copy src=obj model=1111111111111111 preset=00000000 kit=aaaa0001 pos=10.50,0.00,0.00 spd=0.00 drv=0 cop=0 origin=pop8m
1700000002300 veh id=11 role=copy src=npc model=bf0a70c52349c98f preset=00000000 kit=11111111 pos=21.00,0.00,0.00 spd=11.50 drv=1 cop=0 origin=pop8m
1700000002300 veh id=local role=local src=local model=2222222222222222 preset=deadbeef kit=bbbb0002 pos=50.00,0.00,0.00 spd=5.00 drv=1 cop=0 origin=pop6
"""


class CensusTests(unittest.TestCase):
    def test_parse_lines_reads_header_snap_peds_vehicles_and_optional_owner(self):
        lines = SAMPLE_A.splitlines() + [
            "1700000002000 veh id=local role=own src=player model=3333333333333333 preset=none kit=none pos=1.00,0.00,0.00 spd=4.00 drv=1 cop=0 origin=pop7m owner=1"
        ]
        head, snaps, bad = census.parse_lines(lines)
        self.assertEqual(bad, 0)
        self.assertEqual(head["build"], "195")
        self.assertEqual(len(snaps), 1)
        snap = snaps[0]
        self.assertEqual(snap.wall_ms, 1700000002000)
        self.assertEqual(snap.player, 1)
        self.assertEqual(snap.pop_src, 1)
        self.assertEqual(snap.wanted, 0)
        self.assertTrue(snap.pool_ok)
        self.assertEqual(snap.peds["own_foot"], 4)
        self.assertEqual(len(snap.vehicles), 6)
        self.assertEqual(snap.vehicles[0].shared_id, 10)
        self.assertIsNone(snap.vehicles[0].player_owner)
        self.assertIsNone(snap.vehicles[3].shared_id)
        self.assertTrue(snap.vehicles[1].cop_driver)
        self.assertEqual(snap.vehicles[1].preset, "8bde041c")
        self.assertEqual(snap.vehicles[1].kit, "e94c8542")
        self.assertEqual(snap.vehicles[5].src, "player")
        self.assertEqual(snap.vehicles[5].player_owner, 1)

    def test_parse_lines_tolerates_truncated_and_malformed_lines_and_counts_them(self):
        lines = [
            "1000 start unix_ms=1000 build=195 v=1",
            "garbage line without timestamp",
            "1000 snap player=1 pos=0,0,0 pop_src=1 wanted=0 vehicles=2 pool_ok=1",
            "1000 peds own_foot=3 copy_foot=1 own_drv=2 copy_drv=0",
            "1000 veh id=1 role=own src=obj model=1111111111111111 preset=00000000 kit=aaaa0001 pos=5,0,0 spd=0 drv=0 cop=0 origin=pop4",
            # Mid-write truncations and malformed values:
            "1000 veh id=2 role=own src=obj model=1111111111111111 preset=00000000 kit=aaaa0001 pos=5,0",
            "1000 veh id=3 role=own src=obj model=1111111111111111 pos=nan,0,0 spd=0 drv=0 cop=0 origin=pop4",
            "1000 veh id=4 role=own src=obj model=1111111111111111 pos=1,2,3 spd=inf drv=0 cop=0 origin=pop4",
            "1000 veh id=5 role=own src=ob",
            "1000 unknown foo=bar",
            # Truncated snap resets current so following veh doesn't attach to snap 1000:
            "2000 snap player=1 pos=1,2",
            "2000 veh id=6 role=own src=obj model=1111111111111111 pos=1,2,3 spd=0 drv=0 cop=0 origin=pop4",
        ]
        head, snaps, bad = census.parse_lines(lines)
        self.assertEqual(head["build"], "195")
        self.assertEqual(len(snaps), 1)
        self.assertEqual(len(snaps[0].vehicles), 1)
        self.assertEqual(snaps[0].vehicles[0].shared_id, 1)
        self.assertEqual(bad, 8)

    def test_pair_snapshots_matches_nearest_one_to_one_within_limit(self):
        def make(ms, pool_ok=True):
            return census.Snapshot(ms, 1, (0.0, 0.0, 0.0), 1, 0, pool_ok)

        snaps_a = [make(1000), make(3000), make(5000), make(7000, pool_ok=False)]
        snaps_b = [make(1400), make(2900), make(4950), make(5200), make(7010)]
        pairs = census.pair_snapshots(snaps_a, snaps_b, max_gap_ms=1000)
        self.assertEqual(
            [(a.wall_ms, b.wall_ms, gap) for a, b, gap in pairs],
            [
                (1000, 1400, 400),
                (3000, 2900, 100),
                (5000, 4950, 50),
            ],
        )

    def test_pair_snapshots_rejects_gaps_over_one_second(self):
        def make(ms):
            return census.Snapshot(ms, 1, (0.0, 0.0, 0.0), 1, 0, True)

        pairs = census.pair_snapshots([make(1000)], [make(2001)], max_gap_ms=1000)
        self.assertEqual(pairs, [])
        pairs_edge = census.pair_snapshots([make(1000)], [make(2000)], max_gap_ms=1000)
        self.assertEqual(len(pairs_edge), 1)

    def test_filter_pairs_by_player_dist_drops_distant_pairs(self):
        sa1 = census.Snapshot(1000, 1, (0.0, 0.0, 0.0), 1, 0, True)
        sb1 = census.Snapshot(1050, 2, (10.0, 0.0, 0.0), 1, 0, True)
        sa2 = census.Snapshot(3000, 1, (0.0, 0.0, 0.0), 1, 0, True)
        sb2 = census.Snapshot(3050, 2, (80.0, 0.0, 0.0), 1, 0, True)
        pairs = [(sa1, sb1, 50), (sa2, sb2, 50)]
        kept, dropped = census.filter_pairs_by_player_dist(pairs, 50.0)
        self.assertEqual(len(kept), 1)
        self.assertEqual(kept[0][0].wall_ms, 1000)
        self.assertEqual(dropped, 1)

    def test_infer_default_kits_ignores_invalid_pool_snapshots(self):
        lines = [
            "1000 snap player=1 pos=0,0,0 pop_src=1 wanted=0 vehicles=3 pool_ok=0",
            "1000 veh id=1 role=own src=obj model=aaaaaaaaaaaaaaaa preset=00000000 kit=99999999 pos=1,0,0 spd=0 drv=0 cop=0 origin=pop4",
            "1000 veh id=2 role=own src=obj model=aaaaaaaaaaaaaaaa preset=00000000 kit=99999999 pos=2,0,0 spd=0 drv=0 cop=0 origin=pop4",
            "1000 veh id=3 role=own src=obj model=aaaaaaaaaaaaaaaa preset=00000000 kit=99999999 pos=3,0,0 spd=0 drv=0 cop=0 origin=pop4",
            "3000 snap player=1 pos=0,0,0 pop_src=1 wanted=0 vehicles=1 pool_ok=1",
            "3000 veh id=4 role=own src=obj model=aaaaaaaaaaaaaaaa preset=00000000 kit=11111111 pos=1,0,0 spd=0 drv=0 cop=0 origin=pop4",
        ]
        _, snaps, _ = census.parse_lines(lines)
        defaults = census.infer_default_kits(snaps)
        self.assertEqual(defaults["aaaaaaaaaaaaaaaa"], "11111111")

    def test_compare_restricts_to_overlap_and_splits_by_motion_and_variant(self):
        head_a, snaps_a, bad_a = census.parse_lines(SAMPLE_A.splitlines())
        head_b, snaps_b, bad_b = census.parse_lines(SAMPLE_B.splitlines())
        pairs = census.pair_snapshots(snaps_a, snaps_b)
        defaults = census.infer_default_kits([s for sa, sb, _ in pairs for s in (sa, sb)])
        comp = census.compare(pairs, defaults)

        # Car 99 at x=-140 is outside the 120 m comparison radius, so it is excluded.
        # Remaining distinct car-observations:
        #   id=10: both (parked, ordinary) -> same model & version
        #   id=11: both (moving, police/variant) -> same model, DIFFERENT version
        #   id=12: A-only shared (moving, ordinary)
        #   A local: parked, ordinary
        #   B local: moving, police/variant (non-zero preset=deadbeef)
        all_t = comp.buckets["all"]
        self.assertEqual(all_t.total, 5)
        self.assertEqual(all_t.both, 2)
        self.assertEqual(all_t.same_model, 2)
        self.assertEqual(all_t.version_comparable, 2)
        self.assertEqual(all_t.same_version, 1)
        self.assertEqual(all_t.only_a_shared, 1)
        self.assertEqual(all_t.only_b_shared, 0)
        self.assertEqual(all_t.only_a_local, 1)
        self.assertEqual(all_t.only_b_local, 1)

        pol = comp.buckets["police/variant"]
        self.assertEqual(pol.total, 2)
        self.assertEqual(pol.both, 1)
        self.assertEqual(pol.same_model, 1)
        self.assertEqual(pol.same_version, 0)
        self.assertEqual(pol.only_b_local, 1)

        ord_t = comp.buckets["ordinary"]
        self.assertEqual(ord_t.total, 3)
        self.assertEqual(ord_t.both, 1)
        self.assertEqual(ord_t.same_version, 1)
        self.assertEqual(ord_t.only_a_shared, 1)
        self.assertEqual(ord_t.only_a_local, 1)

        mov = comp.buckets["moving"]
        self.assertEqual(mov.total, 3)
        self.assertEqual(mov.both, 1)

        prk = comp.buckets["parked"]
        self.assertEqual(prk.total, 2)
        self.assertEqual(prk.both, 1)

        # Per-car shared-id summaries:
        self.assertEqual(comp.car_summaries["all"].seen, 3)
        self.assertEqual(comp.car_summaries["all"].both, 2)
        self.assertEqual(comp.car_summaries["all"].same_version, 1)
        self.assertEqual(comp.car_summaries["police/variant"].seen, 1)
        self.assertEqual(comp.car_summaries["police/variant"].both, 1)
        self.assertEqual(comp.car_summaries["police/variant"].same_version, 0)
        self.assertEqual(comp.car_summaries["cop-driven"].seen, 1)

        report = census.format_report(
            "a.txt", "b.txt", head_a, head_b, snaps_a, snaps_b, comp, bad_a=bad_a, bad_b=bad_b
        )
        self.assertIn("5 observations", report)
        self.assertIn("distinct shared cars", report)
        self.assertIn("without a shared id, distinct cars cannot be counted", report)
        self.assertIn("both games (same shared id): 2 (40.0%, 2.0/snap)", report)
        self.assertIn("police/variant (non-default version)", report)
        self.assertIn("top version mismatches", report)

    def test_inner_radius_looks_up_in_full_150m_list_before_calling_missing(self):
        # Car 10 sits at 119.5 m in A and 120.5 m in B (both well inside 150 m).
        # With inner radius 120 m, it must match in BOTH games instead of being called missing.
        # Car 20 sits at 135 m in A only: outside 120 m inner radius, so excluded.
        # Car 30 sits at 119 m in A and is truly absent in B: counted as A-only shared.
        lines_a = [
            "1000 snap player=1 pos=0,0,0 pop_src=1 wanted=0 vehicles=3 pool_ok=1",
            "1000 veh id=10 role=own src=obj model=1111111111111111 preset=00000000 kit=aaaa0001 pos=119.5,0,0 spd=0 drv=0 cop=0 origin=pop4",
            "1000 veh id=20 role=own src=obj model=1111111111111111 preset=00000000 kit=aaaa0001 pos=135.0,0,0 spd=0 drv=0 cop=0 origin=pop4",
            "1000 veh id=30 role=own src=obj model=1111111111111111 preset=00000000 kit=aaaa0001 pos=119.0,0,0 spd=0 drv=0 cop=0 origin=pop4",
        ]
        lines_b = [
            "1000 snap player=2 pos=0,0,0 pop_src=1 wanted=0 vehicles=1 pool_ok=1",
            "1000 veh id=10 role=copy src=obj model=1111111111111111 preset=00000000 kit=aaaa0001 pos=120.5,0,0 spd=0 drv=0 cop=0 origin=pop8m",
        ]
        _, sa, _ = census.parse_lines(lines_a)
        _, sb, _ = census.parse_lines(lines_b)
        pairs = census.pair_snapshots(sa, sb)
        comp = census.compare(pairs, {}, radius=120.0)
        all_t = comp.buckets["all"]
        self.assertEqual(all_t.both, 1)
        self.assertEqual(all_t.only_a_shared, 1)
        self.assertEqual(all_t.only_b_shared, 0)
        self.assertEqual(all_t.total, 2)

    def test_unread_versions_and_kits_are_not_counted_as_matches(self):
        # id=1: both read and equal -> comparable + same_version
        # id=2: both unread (preset=none kit=none) -> NOT comparable, NOT a match
        # id=3: one unread (A read, B unread) -> one_unread bucket, NOT a match
        # id=4: both read and different -> comparable, mismatch
        lines_a = [
            "1000 snap player=1 pos=0,0,0 pop_src=1 wanted=0 vehicles=4 pool_ok=1",
            "1000 veh id=1 role=own src=obj model=1111111111111111 preset=00000000 kit=aaaa0001 pos=10,0,0 spd=0 drv=0 cop=0 origin=pop4",
            "1000 veh id=2 role=own src=obj model=1111111111111111 preset=none kit=none pos=20,0,0 spd=0 drv=0 cop=0 origin=pop4",
            "1000 veh id=3 role=own src=obj model=1111111111111111 preset=00000000 kit=aaaa0001 pos=30,0,0 spd=0 drv=0 cop=0 origin=pop4",
            "1000 veh id=4 role=own src=obj model=1111111111111111 preset=00000000 kit=aaaa0001 pos=40,0,0 spd=0 drv=0 cop=0 origin=pop4",
        ]
        lines_b = [
            "1000 snap player=2 pos=0,0,0 pop_src=1 wanted=0 vehicles=4 pool_ok=1",
            "1000 veh id=1 role=copy src=obj model=1111111111111111 preset=00000000 kit=aaaa0001 pos=10,0,0 spd=0 drv=0 cop=0 origin=pop8m",
            "1000 veh id=2 role=copy src=obj model=1111111111111111 preset=none kit=none pos=20,0,0 spd=0 drv=0 cop=0 origin=pop8m",
            "1000 veh id=3 role=copy src=obj model=1111111111111111 preset=none kit=none pos=30,0,0 spd=0 drv=0 cop=0 origin=pop8m",
            "1000 veh id=4 role=copy src=obj model=1111111111111111 preset=00000000 kit=bbbb0002 pos=40,0,0 spd=0 drv=0 cop=0 origin=pop8m",
        ]
        _, sa, _ = census.parse_lines(lines_a)
        _, sb, _ = census.parse_lines(lines_b)
        pairs = census.pair_snapshots(sa, sb)
        comp = census.compare(pairs, {})

        # Direct predicate checks:
        self.assertFalse(census.version_matches(sa[0].vehicles[1], sb[0].vehicles[1]))
        self.assertFalse(census.kit_matches(sa[0].vehicles[1], sb[0].vehicles[1]))
        self.assertFalse(census.version_matches(sa[0].vehicles[2], sb[0].vehicles[2]))
        self.assertFalse(census.kit_matches(sa[0].vehicles[2], sb[0].vehicles[2]))
        self.assertTrue(census.version_matches(sa[0].vehicles[0], sb[0].vehicles[0]))

        all_t = comp.buckets["all"]
        self.assertEqual(all_t.both, 4)
        self.assertEqual(all_t.same_model, 4)
        self.assertEqual(all_t.version_comparable, 2)
        self.assertEqual(all_t.same_version, 1)
        self.assertEqual(all_t.version_both_unread, 1)
        self.assertEqual(all_t.version_one_unread, 1)
        self.assertEqual(all_t.kit_comparable, 2)
        self.assertEqual(all_t.same_kit, 1)

        cs = comp.car_summaries["all"]
        self.assertEqual(cs.seen, 4)
        self.assertEqual(cs.both, 4)
        self.assertEqual(cs.version_comparable, 2)
        self.assertEqual(cs.same_version, 1)
        self.assertEqual(cs.version_both_unread, 1)
        self.assertEqual(cs.version_one_unread, 1)

    def test_player_vehicles_duplicates_and_unshared_twins(self):
        # 1) New-format player car (owner=1 on both sides) -> player_vehicles.both
        # 2) Legacy-format player car (src=local on B, role=copy src=player on A, same model within 3.5 m) -> player_vehicles.both
        # 3) Duplicate shared id=50 in A -> dup_shared_a == 1, NOT in only_a_local
        # 4) Unshared twin (same model within 3.5 m) -> unshared_twin == 1 (counted once, not twice!)
        # 5) Unshared car 5 m apart (outside 3.5 m) -> truly one-game local on both sides (A:1, B:1)
        lines_a = [
            "1000 snap player=1 pos=0,0,0 pop_src=1 wanted=0 vehicles=6 pool_ok=1",
            "1000 veh id=local role=own src=player model=1111111111111111 preset=00000000 kit=aaaa0001 pos=2,0,0 spd=5 drv=1 cop=0 origin=pop7m owner=1",
            "1000 veh id=local role=copy src=player model=2222222222222222 preset=00000000 kit=bbbb0002 pos=15,0,0 spd=5 drv=1 cop=0 origin=pop8m",
            "1000 veh id=50 role=own src=obj model=3333333333333333 preset=00000000 kit=cccc0003 pos=25,0,0 spd=0 drv=0 cop=0 origin=pop6",
            "1000 veh id=50 role=own src=obj model=3333333333333333 preset=00000000 kit=cccc0003 pos=26,0,0 spd=0 drv=0 cop=0 origin=pop6",
            "1000 veh id=local role=local src=local model=4444444444444444 preset=33a36a69 kit=dddd0004 pos=40,0,0 spd=0 drv=0 cop=0 origin=pop8m",
            "1000 veh id=local role=local src=local model=5555555555555555 preset=00000000 kit=eeee0005 pos=60,0,0 spd=0 drv=0 cop=0 origin=pop6",
        ]
        lines_b = [
            "1000 snap player=2 pos=15,0,0 pop_src=1 wanted=0 vehicles=5 pool_ok=1",
            "1000 veh id=local role=copy src=player model=1111111111111111 preset=00000000 kit=aaaa0001 pos=2.5,0,0 spd=5 drv=1 cop=0 origin=pop8m owner=1",
            "1000 veh id=local role=local src=local model=2222222222222222 preset=00000000 kit=bbbb0002 pos=15.5,0,0 spd=5 drv=1 cop=0 origin=pop7m",
            "1000 veh id=50 role=copy src=obj model=3333333333333333 preset=00000000 kit=cccc0003 pos=25.2,0,0 spd=0 drv=0 cop=0 origin=pop8m",
            "1000 veh id=local role=local src=local model=4444444444444444 preset=33a36a69 kit=dddd0004 pos=42.0,0,0 spd=0 drv=0 cop=0 origin=pop8m",
            "1000 veh id=local role=local src=local model=5555555555555555 preset=00000000 kit=eeee0005 pos=65.0,0,0 spd=0 drv=0 cop=0 origin=pop6",
        ]
        _, sa, _ = census.parse_lines(lines_a)
        _, sb, _ = census.parse_lines(lines_b)
        pairs = census.pair_snapshots(sa, sb)
        comp = census.compare(pairs, {})

        self.assertEqual(comp.player_vehicles.both, 2)
        self.assertEqual(comp.player_vehicles.only_one, 0)
        self.assertEqual(comp.dup_shared_a, 1)
        self.assertEqual(comp.dup_shared_b, 0)

        all_t = comp.buckets["all"]
        self.assertEqual(all_t.both, 1)  # id=50
        self.assertEqual(all_t.unshared_twin, 1)  # model 4444... within 2 m
        self.assertEqual(all_t.only_a_local, 1)  # model 5555... at 60 m
        self.assertEqual(all_t.only_b_local, 1)  # model 5555... at 65 m
        self.assertEqual(all_t.total, 4)

    def test_per_car_summary_deduplicates_across_snapshots_and_distance_bands(self):
        # Parked shared id=10 appears in 3 snapshots -> 3 observations, 1 distinct shared car.
        # Unmatched A-local cars sit at 30 m (0-55 m), 70 m (55-100 m), 110 m (100-150 m).
        lines_a = []
        lines_b = []
        for idx, ms in enumerate((1000, 3000, 5000)):
            lines_a.extend([
                f"{ms} snap player=1 pos=0,0,0 pop_src=1 wanted=0 vehicles=4 pool_ok=1",
                f"{ms} veh id=10 role=own src=obj model=1111111111111111 preset=00000000 kit=aaaa0001 pos=10,0,0 spd=0 drv=0 cop=0 origin=pop6",
                f"{ms} veh id=local role=local src=local model=2222222222222222 preset=none kit=none pos=30,0,0 spd=0 drv=0 cop=0 origin=pop6",
                f"{ms} veh id=local role=local src=local model=2222222222222222 preset=none kit=none pos=70,0,0 spd=0 drv=0 cop=0 origin=pop6",
                f"{ms} veh id=local role=local src=local model=2222222222222222 preset=none kit=none pos=110,0,0 spd=0 drv=0 cop=0 origin=pop6",
            ])
            lines_b.extend([
                f"{ms} snap player=2 pos=0,0,0 pop_src=1 wanted=0 vehicles=1 pool_ok=1",
                f"{ms} veh id=10 role=copy src=obj model=1111111111111111 preset=00000000 kit=aaaa0001 pos=10,0,0 spd=0 drv=0 cop=0 origin=pop8m",
            ])
        _, sa, _ = census.parse_lines(lines_a)
        _, sb, _ = census.parse_lines(lines_b)
        pairs = census.pair_snapshots(sa, sb)
        comp = census.compare(pairs, {}, radius=120.0)

        self.assertEqual(comp.buckets["all"].both, 3)
        self.assertEqual(comp.car_summaries["all"].seen, 1)
        self.assertEqual(comp.car_summaries["all"].both, 1)
        self.assertEqual(comp.car_summaries["all"].same_version, 1)

        bands = comp.only_one_bands["A local"]
        self.assertEqual(bands["0-55 m"], 3)
        self.assertEqual(bands["55-100 m"], 3)
        self.assertEqual(bands["100-150 m"], 3)

        report = census.format_report("a.txt", "b.txt", {}, {}, sa, sb, comp)
        self.assertIn("only-one-game observations by distance from player", report)
        self.assertIn("0-55 m: 3 (33.3%)", report)
        self.assertIn("55-100 m: 3 (33.3%)", report)
        self.assertIn("100-150 m: 3 (33.3%)", report)
        self.assertIn("only A: 3.0/snap, only B: 0.0/snap", report)

    def test_inferred_default_kit_flags_non_default_kit_with_zero_preset(self):
        lines = [
            "1000 snap player=1 pos=0,0,0 pop_src=1 wanted=0 vehicles=3 pool_ok=1",
            "1000 veh id=1 role=own src=obj model=aaaaaaaaaaaaaaaa preset=00000000 kit=11111111 pos=1,0,0 spd=0 drv=0 cop=0 origin=pop4",
            "1000 veh id=2 role=own src=obj model=aaaaaaaaaaaaaaaa preset=00000000 kit=11111111 pos=2,0,0 spd=0 drv=0 cop=0 origin=pop4",
            "1000 veh id=3 role=own src=obj model=aaaaaaaaaaaaaaaa preset=00000000 kit=22222222 pos=3,0,0 spd=0 drv=0 cop=0 origin=pop4",
        ]
        _, snaps, _ = census.parse_lines(lines)
        defaults = census.infer_default_kits(snaps)
        self.assertEqual(defaults["aaaaaaaaaaaaaaaa"], "11111111")
        self.assertFalse(census.is_variant(snaps[0].vehicles[0], defaults))
        self.assertTrue(census.is_variant(snaps[0].vehicles[2], defaults))

    def test_cli_infers_default_kits_only_from_valid_paired_snapshots_and_applies_flags(self):
        # Snapshot 1000 is unpaired in A and has kit=99999999 (must NOT become default).
        # Snapshot 3000 is paired and within --max-player-dist, with kit=11111111 (becomes default).
        # Snapshot 5000 is paired but players are 100 m apart (dropped by --max-player-dist 50).
        log_a = "\n".join([
            "1000 start unix_ms=1000 build=195 v=1",
            "1000 snap player=1 pos=0,0,0 pop_src=1 wanted=0 vehicles=3 pool_ok=1",
            "1000 veh id=1 role=own src=obj model=aaaaaaaaaaaaaaaa preset=00000000 kit=99999999 pos=5,0,0 spd=0 drv=0 cop=0 origin=pop6",
            "1000 veh id=2 role=own src=obj model=aaaaaaaaaaaaaaaa preset=00000000 kit=99999999 pos=6,0,0 spd=0 drv=0 cop=0 origin=pop6",
            "1000 veh id=3 role=own src=obj model=aaaaaaaaaaaaaaaa preset=00000000 kit=99999999 pos=7,0,0 spd=0 drv=0 cop=0 origin=pop6",
            "3000 snap player=1 pos=0,0,0 pop_src=1 wanted=0 vehicles=1 pool_ok=1",
            "3000 veh id=10 role=own src=obj model=aaaaaaaaaaaaaaaa preset=00000000 kit=11111111 pos=10,0,0 spd=0 drv=0 cop=0 origin=pop6",
            "5000 snap player=1 pos=0,0,0 pop_src=1 wanted=0 vehicles=1 pool_ok=1",
            "5000 veh id=20 role=own src=obj model=aaaaaaaaaaaaaaaa preset=00000000 kit=99999999 pos=10,0,0 spd=0 drv=0 cop=0 origin=pop6",
            "5000 veh id=truncated",
        ]) + "\n"
        log_b = "\n".join([
            "3000 start unix_ms=3000 build=195 v=1",
            "3000 snap player=2 pos=5,0,0 pop_src=1 wanted=0 vehicles=1 pool_ok=1",
            "3000 veh id=10 role=copy src=obj model=aaaaaaaaaaaaaaaa preset=00000000 kit=11111111 pos=10,0,0 spd=0 drv=0 cop=0 origin=pop8m",
            "5000 snap player=2 pos=100,0,0 pop_src=1 wanted=0 vehicles=1 pool_ok=1",
            "5000 veh id=20 role=copy src=obj model=aaaaaaaaaaaaaaaa preset=00000000 kit=99999999 pos=10,0,0 spd=0 drv=0 cop=0 origin=pop8m",
        ]) + "\n"
        with tempfile.TemporaryDirectory() as tmp:
            pa = Path(tmp) / "a.txt"
            pb = Path(tmp) / "b.txt"
            pa.write_text(log_a, encoding="utf-8")
            pb.write_text(log_b, encoding="utf-8")
            buf = io.StringIO()
            with contextlib.redirect_stdout(buf):
                rc = census.main([str(pa), str(pb), "--radius", "110", "--max-player-dist", "50"])
            self.assertEqual(rc, 0)
            out = buf.getvalue()
            self.assertIn("1 bad lines", out)
            self.assertIn("paired snapshots: 1", out)
            self.assertIn("1 dropped > 50.0 m", out)
            self.assertIn("comparison radius: 110 m", out)
            # Car 10 has kit=11111111 which must be classified as ordinary (not police/variant)
            # because the unpaired/dropped kit=99999999 snapshots were excluded from default inference.
            self.assertIn("ordinary (default version): 1 distinct shared cars", out)
            self.assertIn("police/variant (non-default version): 0 distinct shared cars", out)


if __name__ == "__main__":
    unittest.main()
