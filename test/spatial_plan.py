import json
from pathlib import Path
import subprocess
import sys
import unittest


PLANNER = Path(__file__).resolve().parents[1] / "scripts" / "spatial-plan.py"


class SpatialPlanTest(unittest.TestCase):
    def run_plan(self, cube, vector, *shares):
        return subprocess.run(
            [sys.executable, str(PLANNER), "--cube", str(cube), "--vector", str(vector), *shares],
            capture_output=True, text=True, timeout=10,
        )

    def budget(self, cube, vector, *shares):
        result = self.run_plan(cube, vector, *shares)
        self.assertEqual(result.returncode, 0, result.stderr)
        plan = json.loads(result.stdout)
        instances = plan["instances"]
        for unit, total in [("cube", cube), ("vector", vector), ("groups", plan["total_groups"])]:
            self.assertEqual(sum(item[unit] for item in instances.values()), total)
        for item in instances.values():
            self.assertGreaterEqual(item["groups"], 1)
            self.assertEqual(item["cube"] * vector, item["vector"] * cube)
            self.assertEqual(item["compute_limit"], f"groups:{item['groups']}")
        return {name: item["groups"] for name, item in instances.items()}

    def test_950dt_exact_fit(self):
        self.assertEqual(self.budget(32, 64, "a=20", "b=30", "c=50"), {"a": 6, "b": 10, "c": 16})

    def test_independent_rounding_would_overcommit(self):
        shares = ("a=33", "b=33", "c=34")
        expected = {"a": 11, "b": 10, "c": 11}
        self.assertEqual(self.budget(32, 64, *shares), expected)
        self.assertEqual(self.budget(32, 64, *reversed(shares)), expected)

    def test_minimum_group_and_arbitrary_core_ratio(self):
        self.assertEqual(self.budget(24, 36, "a=1", "b=99"), {"a": 1, "b": 11})
        self.assertEqual(self.budget(7, 13, "a=100"), {"a": 1})

    def test_reject_impossible_or_ambiguous_plan(self):
        for cube, vector, shares in [
            (32, 64, ("a=20", "b=30")),
            (32, 64, ("a=60", "b=70")),
            (32, 64, ("a=20", "a=80")),
            (32, 64, ("a=0", "b=100")),
            (32, 64, ("a=NaN", "b=100")),
            (7, 13, ("a=50", "b=50")),
            (0, 64, ("a=100",)),
        ]:
            with self.subTest(cube=cube, vector=vector, shares=shares):
                result = self.run_plan(cube, vector, *shares)
                self.assertEqual(result.returncode, 2, result.stderr)
                self.assertEqual(result.stdout, "")


if __name__ == "__main__":
    unittest.main()
