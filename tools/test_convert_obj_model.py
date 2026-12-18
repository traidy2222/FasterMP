import json
import runpy
import tempfile
import unittest
from pathlib import Path

tool = runpy.run_path(str(Path(__file__).with_name("convert_obj_model.py")))
convert, main, Refused = tool["convert"], tool["main"], tool["Refused"]

# A 2 x 1 x 0.5 box, y up, quads, no normals, origin off to one side.
BOX = """o box
v 1 0 0
v 3 0 0
v 3 0.5 0
v 1 0.5 0
v 1 0 -1
v 3 0 -1
v 3 0.5 -1
v 1 0.5 -1
f 1 2 3 4
f 6 5 8 7
f 5 1 4 8
f 2 6 7 3
f 4 3 7 8
f 5 6 2 1
"""


def load(text):
    return json.loads(text)["parts"][0]


class Convert(unittest.TestCase):
    def test_box_axes_origin_and_sharp_normals(self):
        text, report = convert(BOX, "box")
        part = load(text)
        # Six sides of 4 corners each (sharp edges keep their own normals), 2 triangles each.
        self.assertEqual((report["corners"], report["faces"]), (24, 12))
        self.assertEqual(report["size_m"], [2.0, 1.0, 0.5])
        xs, ys, zs = ([c[a] for c in part["corners"]] for a in range(3))
        # Bottom centre at the origin; y up became z up.
        self.assertEqual((min(xs), max(xs), min(ys), max(ys), min(zs), max(zs)), (-1, 1, -0.5, 0.5, 0, 0.5))
        for c in part["corners"]:
            self.assertAlmostEqual(sum(v * v for v in c[3:]), 1, places=4)
            self.assertEqual(sorted(abs(v) for v in c[3:]), [0, 0, 1])
        # Every normal points out of the box (counter-clockwise faces, as OBJ keeps them).
        for f in part["faces"]:
            a = part["corners"][f[0]]
            centre = [0, 0, 0.25]
            self.assertGreater(sum((a[k] - centre[k]) * a[3 + k] for k in range(3)), 0)

    def test_given_normals_negative_indices_and_flip(self):
        tri = "v 0 0 0\nv 1 0 0\nv 0 1 0\nvn 0 0 2\nvt 0 0\nf -3/1/1 -2/1/1 -1/1/1\n"
        part = load(convert(tri, "t", up="z", keep_origin=True)[0])
        self.assertEqual(part["corners"][0], [0, 0, 0, 0, 0, 1])
        self.assertEqual(part["faces"], [[0, 1, 2]])
        flipped = load(convert(tri, "t", up="z", keep_origin=True, flip=True)[0])
        self.assertEqual(flipped["faces"], [[0, 1, 2]])
        self.assertEqual(flipped["corners"][1][:3], [0, 1, 0])

    def test_smooth_normals_on_a_shallow_fold(self):
        fold = "v 0 0 0\nv 1 0 0.1\nv 0 1 0\nv -1 0 0.1\nf 1 2 3\nf 1 3 4\n"
        part = load(convert(fold, "f", up="z", keep_origin=True)[0])
        # The shared corners take one averaged normal: 4 corners, not 6.
        self.assertEqual(len(part["corners"]), 4)

    def test_scale_and_reach(self):
        self.assertEqual(convert(BOX, "box", scale=0.01)[1]["size_m"], [0.02, 0.01, 0.005])
        with self.assertRaisesRegex(Refused, "1000 m"):
            convert(BOX, "box", scale=2000)

    def test_dense_shape_is_simplified_to_fit(self):
        rows = 260
        lines = [f"v {i} {j * 0.01} {((i * 7 + j * 3) % 5) * 0.001}" for j in range(rows) for i in range(rows)]
        lines += [f"f {j * rows + i + 1} {j * rows + i + 2} {(j + 1) * rows + i + 2} {(j + 1) * rows + i + 1}"
                  for j in range(rows - 1) for i in range(rows - 1)]
        text, report = convert("\n".join(lines), "grid", up="z")
        self.assertGreater(report["simplified_to_cell_m"], 0)
        part = load(text)
        self.assertLessEqual(len(part["faces"]), 65_535)
        self.assertLessEqual(len(part["corners"]), 65_535)

    def test_refusals(self):
        for bad, why in (("v 0 0 0\nf 1 2 3\n", "missing position"), ("v 0 0 0\n", "no faces"),
                         ("v 0 0 0\nv 1 1 1\nv 2 2 2\nf 1 2 3\n", "no area"), ("v a b c\n", "can't read")):
            with self.assertRaisesRegex(Refused, why):
                convert(bad, "x")
        for name in ("", "Box", "0xabc", "a" * 49, "a-b"):
            with self.assertRaises(Refused):
                convert(BOX, name)

    def test_writes_a_resource(self):
        with tempfile.TemporaryDirectory() as d:
            src, res = Path(d) / "My Chair.obj", Path(d) / "res"
            src.write_text(BOX)
            self.assertEqual(main([str(src), str(res), "--place", "10,20,30", "--heading", "90"]), 0)
            self.assertEqual((res / "resource.toml").read_text(),
                             'models = ["models/my_chair.model.json"]\nmaps = ["maps/my_chair.map.json"]\n')
            entry = json.loads((res / "maps" / "my_chair.map.json").read_text())["objects"][0]
            self.assertEqual(entry, {"model": "my_chair", "pos": [10, 20, 30], "rotation": [0, 0, 90],
                                     "solid": True, "frozen": True, "distance": 150})
            self.assertEqual(json.loads((res / "models" / "my_chair.model.json").read_text())["name"], "my_chair")
            self.assertEqual(main([str(src), str(res), "--place", "1,2"]), 1)
            self.assertEqual(main([str(src), str(res), "--place", "-10,-20.5,3", "--heading", "-90"]), 0)
            entry = json.loads((res / "maps" / "my_chair.map.json").read_text())["objects"][0]
            self.assertEqual((entry["pos"], entry["rotation"]), ([-10, -20.5, 3], [0, 0, -90]))


if __name__ == "__main__":
    unittest.main()
