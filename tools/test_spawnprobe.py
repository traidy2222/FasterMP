import importlib.util
import math
import sys
import unittest
from pathlib import Path

_SPEC = importlib.util.spec_from_file_location(
    "spawnprobe", Path(__file__).with_name("spawnprobe.py")
)
assert _SPEC is not None and _SPEC.loader is not None
sp = importlib.util.module_from_spec(_SPEC)
sys.modules["spawnprobe"] = sp
_SPEC.loader.exec_module(sp)


SAMPLE_LOG = """\
0 start unix_s=1700000000 build=195 main_tid=1001 v=1
0 hook site=veh_create rva=0x792150 status=ok
0 hook site=car_gen rva=0x30ff2f0 status=ok
0 hook site=ped_create rva=0xc4ff40 status=ok
0 hook site=traffic_occ rva=0x1978b10 status=skipped reason=mismatch
500 player pos=100.00,200.00,10.00
1500 player pos=150.00,200.00,10.00
600 hit site=veh_create tid=1001 caller=0x310bb08 via=0x792138 ret=12 refused=0 model=0x111 pop=5 src=0x9 tag=0xa pos=130.00,240.00,10.00
700 hit site=veh_create tid=2002 caller=0x310bb08 via=0x792138 ret=-1 refused=1 model=0x222 pop=5 src=0x9 tag=0xa pos=200.00,200.00,10.00
800 hit site=veh_create tid=1001 caller=0x4ab8455 via=0x792138 ret=13 refused=0 model=0x111 pop=7 src=0x6 tag=0x5 pos=103.00,204.00,10.00
900 hit site=car_gen tid=1001 caller=0xc16991 ret=0 refused=1 model=0x3fffff pop=- src=- tag=0x1 pos=600.00,200.00,10.00
1000 hit site=ped_create tid=2002 caller=0x3b5e54c ret=55 refused=0 model=0x333 pop=5 src=0x7 tag=- pos=-
not a valid line
2000 stop total=5 refused=2 dropped=3
"""


class SpawnProbeSummaryTests(unittest.TestCase):
    def test_parse_and_summarise_tables_and_distances(self) -> None:
        parsed = sp.parse_lines(SAMPLE_LOG.splitlines())
        self.assertEqual(parsed.bad_lines, 1)
        self.assertEqual(len(parsed.hits), 5)
        self.assertEqual(len(parsed.players), 2)

        s = sp.summarise(parsed)
        self.assertEqual(s.total_hits, 5)
        self.assertEqual(s.total_refused, 2)
        self.assertEqual(s.first_player, (100.0, 200.0, 10.0))
        self.assertEqual(s.duration_ms, 1500)

        self.assertEqual(s.by_site["veh_create"], sp.Counts(hits=3, refused=1))
        self.assertEqual(s.by_site["car_gen"], sp.Counts(hits=1, refused=1))
        self.assertEqual(s.by_site["ped_create"], sp.Counts(hits=1, refused=0))

        self.assertEqual(s.by_tid[1001], sp.Counts(hits=3, refused=1))
        self.assertEqual(s.by_tid[2002], sp.Counts(hits=2, refused=1))
        self.assertEqual(s.tid_sites[2002], {"veh_create", "ped_create"})

        self.assertEqual(s.by_pop_src[("veh_create", "5", "0x9")], sp.Counts(hits=2, refused=1))
        self.assertEqual(s.pop_src_models[("veh_create", "5", "0x9")], {"0x111", "0x222"})
        self.assertEqual(s.by_pop_src[("veh_create", "7", "0x6")], sp.Counts(hits=1, refused=0))
        self.assertEqual(s.by_caller[("veh_create", "0x310bb08", "0x792138")], sp.Counts(hits=2, refused=1))

        # Distances from first player position (100, 200, 10):
        # (103, 204, 10) -> 5.0m; (130, 240, 10) -> 50.0m; (200, 200, 10) -> 100.0m
        self.assertEqual(s.dist3_by_site["veh_create"], [5.0, 50.0, 100.0])
        self.assertEqual(s.dist3_by_site["car_gen"], [500.0])
        self.assertNotIn("ped_create", s.dist3_by_site)

        buckets = sp.bucket_counts(s.dist3_by_site["veh_create"])
        self.assertEqual(buckets, {"<50m": 1, "50-100m": 1, "100-200m": 1, "200-400m": 0, ">=400m": 0})

        report = sp.format_summary(s)
        self.assertIn("build=195", report)
        self.assertIn("dropped=3", report)
        self.assertIn("1001*", report)
        self.assertIn("skipped (1): traffic_occ(mismatch)", report)
        self.assertIn("veh_create", report)
        self.assertIn("0x310bb08", report)
        self.assertIn("min=5.0", report)
        self.assertIn("max=500.0", report)

    def test_no_player_position_is_handled_cleanly(self) -> None:
        raw = [
            "0 start unix_s=1 build=195 main_tid=1 v=1",
            "10 hit site=ped_desc tid=1 caller=0x3b586e4 ret=1 refused=0 model=0x10 pop=- src=- tag=- pos=1.00,2.00,3.00",
        ]
        s = sp.summarise(sp.parse_lines(raw))
        self.assertIsNone(s.first_player)
        report = sp.format_summary(s)
        self.assertIn("(no player position logged)", report)

    def test_parse_pos_rejects_nan_and_bad_values(self) -> None:
        self.assertIsNone(sp.parse_pos("-"))
        self.assertIsNone(sp.parse_pos("1,2"))
        self.assertIsNone(sp.parse_pos("nan,0,0"))
        self.assertIsNone(sp.parse_pos("inf,0,0"))
        self.assertEqual(sp.parse_pos("1.5,-2.5,3"), (1.5, -2.5, 3.0))
        self.assertTrue(math.isnan(sp.percentile([], 0.5)))


if __name__ == "__main__":
    unittest.main()
