from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

import cadquery as cq

from renderer import inspection

MODEL = '''import cadquery as cq
from faktory_design.v1 import Design, Drawing, Output, Overall, Sheet
print("wall", 2)
box = cq.Workplane().box(40, 30, 20).faces(">Z").shell(-2)
lid = cq.Workplane().box(40, 30, 3).translate((0, 0, 11))
pin = cq.Workplane().box(4, 4, 4).translate((0, 0, 30))
both = (cq.Assembly(name="case", loc=cq.Location((100, 0, 0)))
        .add(box, name="tray", color=cq.Color("red")).add(lid, name="lid").add(pin, name="pin"))
result = Design([
    Output("case", "assembly", both, True, drawing=Drawing("front", [Overall("x")])),
    Output("tray", "part", box, printable=True),
], instructions=Sheet(title="Case", drawings=[("case", "Front")]))
'''


class InspectionTests(unittest.TestCase):
    def inspect(self, source: str, request: object, files: dict[str, str] | None = None):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        root = Path(directory.name)
        project, dependencies = root / "project", root / "dependencies"
        package = dependencies / "faktory_models" / "m_fixture"
        project.mkdir()
        package.mkdir(parents=True)
        (package.parent / "__init__.py").write_text("")
        (package / "__init__.py").write_text("")
        (dependencies / "dependencies.json").write_text(
            json.dumps(
                {
                    "format": "faktory-model-dependencies-v1",
                    "root_model_id": "fixture",
                    "nodes": [
                        {
                            "model_id": "fixture",
                            "package": "faktory_models.m_fixture",
                            "project_revision": "0" * 64,
                            "dependencies": [],
                        }
                    ],
                },
                separators=(",", ":"),
            )
            + "\n"
        )
        (project / "main.py").write_text(source, encoding="utf-8")
        for name, content in (files or {}).items():
            (project / name).write_text(content, encoding="utf-8")
        (root / "request.json").write_text(json.dumps(request))
        completed = subprocess.run(
            [sys.executable, "-m", "renderer", "inspect", str(project), "main.py",
             str(dependencies), str(root / "output"), str(root / "request.json")],
            capture_output=True, text=True, check=False,
            env={**os.environ, "FAKTORY_DIAGNOSTIC_FILE": str(root / "diagnostic.json")},
        )
        self.assertEqual(completed.stdout, "")
        self.output = root / "output"
        if completed.returncode:
            return completed.stderr, json.loads((root / "diagnostic.json").read_text())
        self.assertFalse((root / "diagnostic.json").exists())
        return completed.stderr, json.loads((self.output / "report.json").read_text())

    def test_measures_placed_assembly_parts(self) -> None:
        _, report = self.inspect(MODEL, {"measures": [
            {"a": "case/tray"},
            {"a": "case/tray", "b": "case/lid"},
            {"a": "case/lid", "b": "case/pin"},
            {"kind": "clashes", "a": "case"},
            {"kind": "section", "a": "tray", "axis": "z", "at": 0},
            {"a": "case/nope"},
        ]})
        size, overlap, gap, clashes, section, missing = report["measures"]
        self.assertEqual(size["size_mm"], [40, 30, 20])
        self.assertEqual(size["min"], [80, -15, -10])
        self.assertAlmostEqual(overlap["overlap_mm3"], 132, places=2)
        self.assertEqual(overlap["distance_mm"], 0)
        self.assertAlmostEqual(gap["distance_mm"], 15.5, places=3)
        self.assertEqual([(c["a"], c["b"]) for c in clashes["clashes"]], [("case/tray", "case/lid")])
        self.assertAlmostEqual(section["area_mm2"], 40 * 30 - 36 * 26, places=2)
        self.assertIn("no part named case/nope", missing["error"])
        self.assertEqual(report["printed"], "wall 2\n")
        self.assertEqual(report["outputs"][0]["parts"], ["case/tray", "case/lid", "case/pin"])

    def test_looks_cut_and_draw(self) -> None:
        _, report = self.inspect(MODEL, {"looks": [
            {"cut": {"axis": "x", "at": 100}, "azimuth": 100, "elevation": 20},
            {"output": "tray", "style": "lines", "angle": "top"},
            {"style": "drawing"},
            {"sheet": 1},
            {"targets": ["case/lid", "case/pin"], "hide": ["case/pin"]},
            {"cut": {"axis": "x", "at": 900}},
        ]})
        looks = report["looks"]
        self.assertEqual([look.get("file") for look in looks],
                         ["0.glb", "1.svg", "2.svg", "3.svg", "4.glb", None])
        for look in looks[:5]:
            self.assertTrue((self.output / "looks" / look["file"]).stat().st_size)
        self.assertAlmostEqual(looks[0]["bounds"]["max"][0], 100, places=3)
        self.assertAlmostEqual(looks[4]["bounds"]["min"][2], 9.5, places=3)
        self.assertIn("misses the geometry", looks[5]["error"])

    def test_a_cut_keeps_a_part_that_sits_inside_another(self) -> None:
        post, screw = cq.Workplane().box(20, 20, 20).val(), cq.Workplane().box(10, 10, 10).val()
        knife = cq.Workplane().box(100, 100, 100).translate((0, 50, 0)).val()
        half = inspection._common(cq.Compound.makeCompound([post, screw]), knife)
        self.assertEqual(sorted(round(solid.Volume()) for solid in half.Solids()), [500, 4000])

    def test_failure_names_the_project_line(self) -> None:
        helper = "import cadquery as cq\n\ndef rounded(r):\n    return cq.Workplane().box(1, 1, 1).edges().fillet(r)\n"
        stderr, details = self.inspect(
            "from helper import rounded\nprint('trying')\nresult = rounded(9)\n", {}, {"helper.py": helper})
        self.assertEqual(stderr, "renderer_error=source_execution_failed\n")
        self.assertEqual((details["file"], details["line"]), ("helper.py", 4))
        self.assertEqual([frame["file"] for frame in details["trace"]], ["main.py", "helper.py"])
        self.assertEqual(details["printed"], "trying\n")
        self.assertNotIn(str(self.output.parent), json.dumps(details))

    def test_syntax_missing_result_and_design_errors(self) -> None:
        _, details = self.inspect("a = 1\nb = (\n", {})
        self.assertEqual((details["code"], details["file"], details["line"]),
                         ("invalid_project_source", "main.py", 2))
        _, details = self.inspect("a = 1\n", {})
        self.assertIn("named result", details["message"])
        _, details = self.inspect(
            "from faktory_design.v1 import Design\nresult = Design([])\n", {})
        self.assertEqual(details["line"], 2)
        self.assertIn("1 through 64 outputs", details["message"])


if __name__ == "__main__":
    unittest.main()
