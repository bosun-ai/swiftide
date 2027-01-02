import io
import json
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path

from compare import GROUP, LIMITS, Timing, compare, highlights, history


class PerformanceReport(unittest.TestCase):
    def test_only_the_last_five_compatible_master_runs_count(self):
        def run(value, environment="linux"):
            return {"benches": [dict(name="index_serial/time", value=value, extra=environment)]}

        runs = [run(t) for t in (900, 1, 2, 3, 4, 800)] + [run(999, "mac")]
        entries = {GROUP: runs, "Rust Benchmark": [run(0)] * 5}
        data = "window.BENCHMARK_DATA = " + json.dumps({"entries": entries}) + ";"
        self.assertEqual(history(data, "linux"), {"index_serial/time": Timing(3, 3)})
        self.assertEqual(history(data, "mac"), {})
        self.assertEqual(compare(123, None, "time").text, "new")

    def test_rejects_unexpected_pages_content(self):
        with self.assertRaises(ValueError):
            history("alert(1)", "linux")

    def test_both_limits_apply_to_increases_and_decreases(self):
        for metric, limit in LIMITS.items():
            for baseline in (limit.minimum * 2, limit.minimum * 100):
                with self.subTest(metric=metric, baseline=baseline):
                    threshold = max(limit.minimum, baseline * limit.percent // 100)
                    self.assertFalse(compare(baseline + threshold, baseline, metric).regression)
                    self.assertFalse(compare(baseline - threshold, baseline, metric).improvement)
                    self.assertTrue(compare(baseline + threshold + 1, baseline, metric).regression)
                    self.assertTrue(compare(baseline - threshold - 1, baseline, metric).improvement)

    def test_one_base_run_does_not_turn_loader_noise_into_a_warning(self):
        base = Timing(646_830)
        change = compare(942_110, base.median_ns, "time", noise=base.minimum_change("load_large"))
        self.assertEqual(change.text, "+45.7%")
        self.assertEqual(change.threshold, 1_000_000)
        self.assertFalse(change.regression)
        self.assertEqual(base.minimum_change("load_many"), 1_000_000)
        self.assertEqual(base.minimum_change("embed_1"), 0)
        self.assertEqual(Timing(646_830, 0).minimum_change("load_large"), 0)

    def test_variation_is_calculated_per_workload_and_resists_one_outlier(self):
        runs = [{"benches": [
            dict(name="load_large/time", value=ns, extra="linux"),
            dict(name="load_many/time", value=1_000_000, extra="linux"),
        ]} for ns in [800_000, 900_000, 1_000_000, 1_100_000, 9_000_000]]
        data = "window.BENCHMARK_DATA = " + json.dumps({"entries": {GROUP: runs}})
        timings = history(data, "linux")
        noisy = timings["load_large/time"]
        self.assertEqual(noisy, Timing(1_000_000, 300_000))
        self.assertEqual(timings["load_many/time"], Timing(1_000_000, 0))
        self.assertFalse(compare(1_300_000, noisy.median_ns, "time", noise=noisy.noise_ns).regression)
        self.assertTrue(compare(1_300_001, noisy.median_ns, "time", noise=noisy.noise_ns).regression)
        self.assertFalse(compare(750_000, noisy.median_ns, "time", noise=noisy.noise_ns).improvement)

    def test_small_peak_differences_stay_visible_without_a_warning(self):
        change = compare(4445, 3669, "peak")
        self.assertEqual(change.text, "+21.2%")
        self.assertFalse(change.regression)
        self.assertTrue(compare(326182, 308104, "peak").regression)

    def test_allocation_free_workloads_can_be_measured_and_budgeted(self):
        self.assertTrue(compare(0, 32, "allocations").improvement)
        self.assertFalse(compare(0, 0, "allocations").regression)
        self.assertTrue(compare(1, 0, "allocations").regression)
        with self.assertRaises(ValueError):
            compare(-1, 0, "allocations")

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
                compare(value, None, "time")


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
                (result / "estimates.json").write_text('{"median":{"point_estimate":1000000}}')
            budgets["load_many"]["allocations"] *= 2
            budgets["code_symbols"]["peak"] = 4445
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
                    row["value"] = 500_000
            base = root / "base.json"
            base.write_text(json.dumps([
                dict(name="text_large/time", value=4_000_000, extra=rows[0]["extra"]),
                dict(name="index_docs/time", value=500, extra="different machine"),
            ]))
            command.extend(["--base", base])
            fallback = subprocess.run(command, check=True, text=True, capture_output=True)
            summary = fallback.stdout.split("<details>")[0]
            self.assertIn("one compatible PR base run", summary)
            self.assertIn("`text_large` | Median time | 4,000.00 µs | 1,000.00 µs | -3,000.00 µs | 🟢 **-75.0%**", summary)
            self.assertNotIn("index_docs", summary)
            runs = []
            for ns in [600_000, 700_000, 800_000, 900_000, 2_000_000]:
                runs.append({"benches": [
                    dict(row, value=ns) if row["name"] == "load_many/time" else row
                    for row in rows
                ]})
            data = {"entries": {GROUP: runs}}
            pages = root / "data.js"
            pages.write_text("window.BENCHMARK_DATA = " + json.dumps(data))
            command.extend(["--history", pages])
            advisory = subprocess.run(command, check=True, text=True, capture_output=True)
            self.assertIn("five compatible master runs", advisory.stdout)
            self.assertNotIn("-75.0%", advisory.stdout)
            self.assertIn("| load_many | 1,000.00 (+25.0%) | 300.00 |", advisory.stdout)
            self.assertEqual(advisory.stdout.count("+100.0% ⚠"), 2)
            enforced = subprocess.run(command + ["--enforce"], text=True, capture_output=True)
            self.assertEqual(enforced.returncode, 1)
            self.assertIn("load_many/allocations", enforced.stderr)
            self.assertNotIn("code_symbols/peak", enforced.stderr)
            self.assertNotIn("load_many/time", enforced.stderr)
            self.assertIn("4,445 (+21.2%)", advisory.stdout)
            self.assertIn("text_large/time", enforced.stderr)
