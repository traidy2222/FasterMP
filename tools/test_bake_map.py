import json
import runpy
import tempfile
import unittest
from pathlib import Path

tool = runpy.run_path(str(Path(__file__).with_name("bake-map.py")))
bake, main, turn, turning = tool["bake"], tool["main"], tool["turn"], tool["turning"]

# A unit triangle at the model's origin, normal up.
TRI = {"version": 1, "name": "tri", "parts": [{"lod": 0, "corners": [[0, 0, 0, 0, 0, 1], [1, 0, 0, 0, 0, 1], [0, 1, 0, 0, 0, 1]], "faces": [[0, 1, 2]]}]}


def obj(model, pos, yaw=0.0, tilt=0.0, solid=True, frozen=True, distance=150):
    return {"model": model, "pos": pos, "rotation": [tilt, 0, yaw], "solid": solid, "frozen": frozen, "distance": distance}


def resource(root, objects, models=(TRI,), extra=""):
    r = Path(root) / "res"
    (r / "models").mkdir(parents=True)
    (r / "maps").mkdir()
    paths = []
    for m in models:
        p = f"models/{m.get('name', 'stock')}.model.json"
        (r / p).write_text(json.dumps(m))
        paths.append(p)
    (r / "maps/a.map.json").write_text(json.dumps({"version": 1, "objects": objects}))
    (r / "resource.toml").write_text(f'{extra}maps = ["maps/a.map.json"]\nmodels = [{", ".join(json.dumps(p) for p in paths)}]\n')
    return r


def entries(results):
    out = []
    for _, _, files in results:
        for p, t in files.items():
            if p.endswith(".map.json"):
                out.extend(json.loads(t).get("objects", []))
    return out


def model_of(results, name):
    for _, _, files in results:
        for p, t in files.items():
            if p == f"models/{name}.model.json":
                return json.loads(t)


class Bake(unittest.TestCase):
    def test_turn_is_counterclockwise_heading(self):
        x, y, z = turn((1, 0, 2), turning([0, 0, 90]))
        self.assertAlmostEqual(x, 0, places=6)
        self.assertAlmostEqual(y, 1, places=6)
        self.assertAlmostEqual(z, 2, places=6)

    def test_turning_matches_the_game(self):
        # Axes the game gave an object set to 30, 20, 45 (GET_OFFSET_FROM_ENTITY_IN_WORLD_COORDS).
        game = [(0.54354, 0.78540, -0.29620), (-0.61238, 0.61235, 0.5), (0.57407, -0.09040, 0.81380)]
        m = turning([30, 20, 45])
        for axis, want in enumerate(game):
            unit = [0, 0, 0]
            unit[axis] = 1
            for k, w in enumerate(turn(unit, m)):
                self.assertAlmostEqual(w, want[k], places=3)

    def test_copies_in_one_cell_become_one_model_where_they_stood(self):
        with tempfile.TemporaryDirectory() as d:
            r = resource(d, [obj("tri", [10, 10, 5]), obj("tri", [20, 10, 5], yaw=90)])
            results, report = bake(r, 200)
            self.assertEqual(report["cells"], 1)
            self.assertEqual(report["donors needed"], 1)
            self.assertEqual(report["named models dropped"], 1)
            [e] = entries(results)
            self.assertEqual(e["pos"], [15, 10, 5])
            self.assertEqual(e["rotation"], [0, 0, 0])
            self.assertTrue(e["frozen"])
            m = model_of(results, e["model"])
            world = [[c[k] + e["pos"][k] for k in range(3)] for c in m["parts"][0]["corners"]]
            want = [[10, 10, 5], [11, 10, 5], [10, 11, 5], [20, 10, 5], [20, 11, 5], [19, 10, 5]]
            for w, g in zip(want, world):
                for k in range(3):
                    self.assertAlmostEqual(w[k], g[k], places=3)
            self.assertEqual(m["parts"][0]["faces"], [[0, 1, 2], [3, 4, 5]])
            # The original named model takes no donor any more.
            self.assertIsNone(model_of(results, "tri"))

    def test_cells_and_solid_bake_apart(self):
        with tempfile.TemporaryDirectory() as d:
            r = resource(d, [obj("tri", [10, 10, 0]), obj("tri", [310, 10, 0]), obj("tri", [12, 10, 0], solid=False)])
            _, report = bake(r, 200)
            self.assertEqual(report["cells"], 3)

    def test_movable_and_stock_copies_stay_tilted_ones_bake(self):
        stock = {"version": 1, "parts": []}
        with tempfile.TemporaryDirectory() as d:
            r = resource(d, [obj("tri", [0, 0, 0], tilt=20), obj("tri", [1, 0, 0], frozen=False),
                             obj("0x29d36e3922988b3d", [2, 0, 0]), obj("tri", [3, 0, 0])], models=(TRI, stock))
            results, report = bake(r, 200)
            self.assertEqual(report["baked copies"], 2)
            self.assertEqual(report["kept named copies"], 1)
            self.assertEqual(report["donors needed"], 2)  # the baked cell and tri itself
            self.assertIsNotNone(model_of(results, "tri"))
            models = [e["model"] for e in entries(results)]
            self.assertEqual(models.count("tri"), 1)
            self.assertIn("0x29d36e3922988b3d", models)

    def test_a_cell_over_one_part_is_split(self):
        g = bake.__globals__  # the tool's own globals, which split() reads
        g["MOST_CORNERS"] = 7  # two triangles of three corners fit, three don't
        try:
            with tempfile.TemporaryDirectory() as d:
                r = resource(d, [obj("tri", [0, 0, 0]), obj("tri", [50, 0, 0]), obj("tri", [0, 50, 0]), obj("tri", [50, 50, 0])])
                results, report = bake(r, 200)
                self.assertGreaterEqual(report["cells"], 2)
                total = 0
                for e in entries(results):
                    n = len(model_of(results, e["model"])["parts"][0]["corners"])
                    self.assertLessEqual(n, 7)
                    total += n
                self.assertEqual(total, 12)  # every copy is still there
        finally:
            g["MOST_CORNERS"] = 65_535

    def test_more_cells_than_one_resource_holds_go_to_more_resources(self):
        with tempfile.TemporaryDirectory() as d:
            r = resource(d, [obj("tri", [i * 300, 0, 0]) for i in range(20)])
            results, report = bake(r, 200)
            self.assertEqual(report["cells"], 20)
            self.assertEqual(report["resources"], 2)
            self.assertEqual([s for s, _, _ in results], ["", "_2"])
            for _, mtext, files in results:
                models = [p for p in files if p.endswith(".model.json")]
                self.assertLessEqual(len(models), 16)
                # Every placed name is a model of the same resource.
                for p, t in files.items():
                    if p.endswith(".map.json"):
                        for e in json.loads(t)["objects"]:
                            self.assertIn(f"models/{e['model']}.model.json", files)
                self.assertIn("maps/a.map.json", mtext)

    def test_reach_covers_the_farthest_copy(self):
        with tempfile.TemporaryDirectory() as d:
            r = resource(d, [obj("tri", [0, 0, 0], distance=100), obj("tri", [100, 0, 0], distance=100)])
            results, _ = bake(r, 200)
            [e] = entries(results)
            self.assertEqual(e["distance"], 150)

    def test_main_writes_a_resource_and_keeps_other_manifest_lines(self):
        with tempfile.TemporaryDirectory() as d:
            r = resource(d, [obj("tri", [0, 0, 0])], extra='client_scripts = ["c.js"]\n')
            (r / "c.js").write_text("// keep")
            out = Path(d) / "out"
            self.assertEqual(main([str(r), str(out)]), 0)
            toml = (out / "res" / "resource.toml").read_text()
            self.assertIn('client_scripts = ["c.js"]', toml)
            self.assertIn('models = ["models/res_baked_1.model.json"]', toml)
            self.assertTrue((out / "res" / "c.js").exists())
            self.assertFalse((out / "res" / "models" / "tri.model.json").exists())
            self.assertEqual(main([str(r), str(out)]), 1)  # never over an earlier result


if __name__ == "__main__":
    unittest.main()
