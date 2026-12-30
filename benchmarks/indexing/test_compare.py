import io
import json
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path

from compare import GROUP, LIMITS, compare, highlights, history


class PerformanceReport(unittest.TestCase):
    def test_only_the_last_five_compatible_master_runs_count(self):
        def run(value, environment="linux"):
            return {"benches": [dict(name="index_serial/time", value=value, extra=environment)]}

        runs = [run(t) for t in (900, 1, 2, 3, 4, 800)] + [run(999, "mac")]
        entries = {GROUP: runs, "Rust Benchmark": [run(0)] * 5}
        data = "window.BENCHMARK_DATA = " + json.dumps({"entries": entries}) + ";"
        self.assertEqual(history(data, "linux"), {"index_serial/time": 3})
        self.assertEqual(history(data, "mac"), {})
        self.assertEqual(compare(123, None, 15), ("new", False))

    def test_rejects_unexpected_pages_content(self):
        with self.assertRaises(ValueError):
            history("alert(1)", "linux")

    def test_flags_only_regressions_above_the_limit(self):
        for metric, limit in LIMITS.items():
            with self.subTest(metric=metric):
                self.assertFalse(compare(75, 100, limit)[1])
                self.assertFalse(compare(100 + limit, 100, limit)[1])
                self.assertTrue(compare(101 + limit, 100, limit)[1])

    def test_allocation_free_workloads_can_be_measured_and_budgeted(self):
        self.assertEqual(compare(0, 32, 2, heap=True), ("-100.0%", False))
        self.assertFalse(compare(0, 0, 2, heap=True)[1])
        self.assertTrue(compare(1, 0, 2, heap=True)[1])
        with self.assertRaises(ValueError):
            compare(-1, 0, 2, heap=True)

    def test_widespread_slowdowns_do_not_hide_heap_savings(self):
        warnings = [(True, -i, f"warning-{i}") for i in range(30)]
        savings = [(True, -i, f"saving-{i}") for i in range(8)]
        savings.append((False, -1, "pipeline"))
        with redirect_stdout(io.StringIO()) as output:
            highlights(warnings, savings, "Timing vs base")
        summary = output.getvalue()
        self.assertEqual(summary.count("warning-"), 4)
        self.assertEqual(summary.count("saving-"), 3)
        self.assertIn("pipeline", summary)
        self.assertIn("**30**", summary)
        self.assertIn("**9**", summary)

    def test_invalid_results_are_errors_even_without_history(self):
        for value in (0, -1, None, float("nan"), float("inf")):
            with self.assertRaises(ValueError):
                compare(value, None, 15)


class ReportIntegration(unittest.TestCase):
    def test_timing_and_heap_regressions_are_advisory_until_enforced(self):
        folder = Path(__file__).parent
        budgets = json.loads((folder / "baselines.json").read_text())
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            for name in set(budgets) | {"index_parallel"}:
                result = root / name / "run" / "new"
                result.mkdir(parents=True)
                meta = {"group_id": name, "throughput": {"Bytes": 1024}}
                (result / "benchmark.json").write_text(json.dumps(meta))
                (result / "estimates.json").write_text('{"median":{"point_estimate":100}}')
            budgets["load_many"]["allocations"] *= 2
            heap = root / "heap.json"
            heap.write_text(json.dumps(budgets))
            output = root / "indexing.json"
            command = [sys.executable, folder / "compare.py", "--heap", heap,
                       "--criterion", root, "--output", output]
            initial = subprocess.run(command, check=True, text=True, capture_output=True)
            self.assertIn("Timing comparison pending", initial.stdout)
            self.assertIn("`load_many` | Allocations", initial.stdout)
            self.assertIn("🔴 **+100.0%**", initial.stdout)
            rows = json.loads(output.read_text())
            self.assertEqual(len(rows), len(budgets) * 4 + 1)
            for row in rows:
                if row["name"] == "text_large/time":
                    row["value"] = 50
            base = root / "base.json"
            base.write_text(json.dumps([
                dict(name="text_large/time", value=400, extra=rows[0]["extra"]),
                dict(name="index_docs/time", value=500, extra="different machine"),
            ]))
            command.extend(["--base", base])
            fallback = subprocess.run(command, check=True, text=True, capture_output=True)
            summary = fallback.stdout.split("<details>")[0]
            self.assertIn("one compatible PR base run", summary)
            self.assertIn("`text_large` | Median time | 0.40 µs | 0.10 µs | 🟢 **-75.0%**", summary)
            self.assertNotIn("index_docs", summary)
            data = {"entries": {GROUP: [{"benches": rows}] * 5}}
            pages = root / "data.js"
            pages.write_text("window.BENCHMARK_DATA = " + json.dumps(data))
            command.extend(["--history", pages])
            advisory = subprocess.run(command, check=True, text=True, capture_output=True)
            self.assertIn("five compatible master runs", advisory.stdout)
            self.assertNotIn("-75.0%", advisory.stdout)
            self.assertEqual(advisory.stdout.count("+100.0% ⚠"), 2)
            enforced = subprocess.run(command + ["--enforce"], text=True, capture_output=True)
            self.assertEqual(enforced.returncode, 1)
            self.assertIn("load_many/allocations", enforced.stderr)
            self.assertIn("text_large/time", enforced.stderr)
