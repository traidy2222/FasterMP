import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
import census


SAMPLE_A = """\
1700000000000 start unix_ms=1700000000000 build=195 v=1
1700000002000 snap player=1 pos=0.00,0.00,0.00 pop_src=1 wanted=0 vehicles=4 pool_ok=1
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
    def test_parse_lines_reads_header_snap_peds_and_vehicles(self):
        head, snaps = census.parse_lines(SAMPLE_A.splitlines())
        self.assertEqual(head["build"], "195")
        self.assertEqual(len(snaps), 1)
        snap = snaps[0]
        self.assertEqual(snap.wall_ms, 1700000002000)
        self.assertEqual(snap.player, 1)
        self.assertEqual(snap.pop_src, 1)
        self.assertEqual(snap.wanted, 0)
        self.assertTrue(snap.pool_ok)
        self.assertEqual(snap.peds["own_foot"], 4)
        self.assertEqual(len(snap.vehicles), 5)
        self.assertEqual(snap.vehicles[0].shared_id, 10)
        self.assertIsNone(snap.vehicles[3].shared_id)
        self.assertTrue(snap.vehicles[1].cop_driver)
        self.assertEqual(snap.vehicles[1].preset, "8bde041c")
        self.assertEqual(snap.vehicles[1].kit, "e94c8542")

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

    def test_compare_restricts_to_overlap_and_splits_by_motion_and_variant(self):
        head_a, snaps_a = census.parse_lines(SAMPLE_A.splitlines())
        head_b, snaps_b = census.parse_lines(SAMPLE_B.splitlines())
        defaults = census.infer_default_kits(snaps_a + snaps_b)
        pairs = census.pair_snapshots(snaps_a, snaps_b)
        comp = census.compare(pairs, defaults)

        # Car 99 at x=-140 is 160 m from player B (x=20), so it must be excluded.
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

        report = census.format_report("a.txt", "b.txt", head_a, head_b, snaps_a, snaps_b, comp)
        self.assertIn("both games (same shared id): 2 (40.0%)", report)
        self.assertIn("police/variant (non-default version)", report)
        self.assertIn("top version mismatches", report)

    def test_inferred_default_kit_flags_non_default_kit_with_zero_preset(self):
        lines = [
            "1000 snap player=1 pos=0,0,0 pop_src=1 wanted=0 vehicles=3 pool_ok=1",
            "1000 veh id=1 role=own src=obj model=aaaaaaaaaaaaaaaa preset=00000000 kit=11111111 pos=1,0,0 spd=0 drv=0 cop=0 origin=pop4",
            "1000 veh id=2 role=own src=obj model=aaaaaaaaaaaaaaaa preset=00000000 kit=11111111 pos=2,0,0 spd=0 drv=0 cop=0 origin=pop4",
            "1000 veh id=3 role=own src=obj model=aaaaaaaaaaaaaaaa preset=00000000 kit=22222222 pos=3,0,0 spd=0 drv=0 cop=0 origin=pop4",
        ]
        _, snaps = census.parse_lines(lines)
        defaults = census.infer_default_kits(snaps)
        self.assertEqual(defaults["aaaaaaaaaaaaaaaa"], "11111111")
        self.assertFalse(census.is_variant(snaps[0].vehicles[0], defaults))
        self.assertTrue(census.is_variant(snaps[0].vehicles[2], defaults))


if __name__ == "__main__":
    unittest.main()
