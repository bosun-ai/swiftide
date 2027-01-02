"""Combine Criterion and dhat results for GitHub Pages and the job summary."""
import argparse
import json
import math
import platform
import subprocess
from dataclasses import dataclass
from pathlib import Path
from statistics import median

GROUP = "Indexing v1"


@dataclass(frozen=True)
class Limit:
    percent: int
    minimum: int  # Native units, including nanoseconds for time.


LIMITS = {
    "time": Limit(15, 50_000),
    "allocations": Limit(2, 8),
    "bytes": Limit(3, 4096),
    "peak": Limit(5, 1024),
}
LOADER_WARMUP_NS = 1_000_000
LOADERS = {"load_large", "load_many"}
UNITS = {"time": "ns", "allocations": "allocations", "bytes": "B", "peak": "B"}
BUDGETS = Path(__file__).with_name("baselines.json")


@dataclass(frozen=True)
class Timing:
    median_ns: float
    # None means a single base artifact, distinct from five identical runs.
    noise_ns: float | None = None

    def minimum_change(self, workload):
        if self.noise_ns is None and workload in LOADERS:
            return LOADER_WARMUP_NS
        return self.noise_ns or 0


def valid(value, *, heap):
    return (type(value) in (int, float) and math.isfinite(value)
            and (value >= 0 if heap else value > 0))


def history(source, environment):
    """Read the action's data file as JSON without evaluating JavaScript."""
    prefix = "window.BENCHMARK_DATA = "
    if not source.startswith(prefix):
        raise ValueError("Unexpected Pages data format")
    data = json.loads(source[len(prefix):].strip().removesuffix(";"))
    samples = {}
    for run in data["entries"].get(GROUP, []):
        for row in run["benches"]:
            if row["name"].endswith("/time") and row.get("extra") == environment:
                samples.setdefault(row["name"], []).append(row["value"])
    timings = {}
    for key, values in samples.items():
        recent = values[-5:]
        if len(recent) < 5:
            continue
        if not all(valid(value, heap=False) for value in recent):
            raise ValueError(f"Invalid timing history for {key}")
        center = median(recent)
        mad = median(abs(value - center) for value in recent)
        timings[key] = Timing(center, 3 * mad)
    return timings


@dataclass(frozen=True)
class Change:
    text: str
    threshold: float | None = None
    regression: bool = False
    improvement: bool = False


def compare(value, reference, metric, *, noise=0):
    heap = metric != "time"
    if not valid(value, heap=heap):
        raise ValueError(f"Invalid measurement {value}")
    if reference is None:
        return Change("new")
    if not valid(reference, heap=heap):
        raise ValueError(f"Invalid baseline {reference}")
    # Allocation-free budgets are explicit promises, even for one allocation.
    if reference == 0:
        return Change("new allocation" if value else "unchanged", 0, regression=value > 0)
    limit = LIMITS[metric]
    threshold = max(reference * limit.percent / 100, limit.minimum, noise)
    difference = value - reference
    return Change(f"{100 * difference / reference:+.1f}%", threshold,
                  regression=difference > threshold, improvement=difference < -threshold)


LABELS = {"time": "Median time", "allocations": "Allocations", "bytes": "Allocated", "peak": "Peak heap"}


def display(metric, value, *, signed=False):
    sign = "+" if signed and value > 0 else ""
    if metric == "time":
        return f"{sign}{value / 1000:,.2f} µs"
    return f"{sign}{value:,}" + ("" if metric == "allocations" else " B")


def highlights(warnings, savings, source):
    print("## Indexing performance\n")
    print(f"Heap vs reviewed Git budgets. {source}\n")
    if not warnings and not savings:
        print("No changes beyond the advisory thresholds.\n")
        return
    print("| Workload | Metric | Reference | Current | Difference | Change |")
    print("|---|---|---:|---:|---:|---:|")
    # Reserve room for each direction when many timings move together.
    red = min(len(warnings), max(4, 8 - len(savings)))
    for _, _, row in sorted(warnings)[:red] + sorted(savings)[:8 - red]:
        print(row)
    print(f"\n🟢 Below reference **{len(savings)}** · 🔴 Above reference **{len(warnings)}**"
          " · Expand for all results.\n")


def report(root, heap, budgets, timings, environment, source="Timing vs five compatible master runs."):
    if not budgets or heap.keys() != budgets.keys():
        raise ValueError("Heap scenarios differ from the reviewed set")
    rows = []
    regressions = []
    warnings = []
    savings = []
    timing_shifts = 0
    details = []
    for name in sorted(set(heap) | {"index_parallel"}):
        folder = root / name / "run" / "new"
        ns = json.loads((folder / "estimates.json").read_text())["median"]["point_estimate"]
        meta = json.loads((folder / "benchmark.json").read_text())
        if meta["group_id"] != name:
            raise ValueError(f"Wrong Criterion group for {name}")
        cells = [name]
        timing = timings.get(f"{name}/time")
        for metric in LIMITS:
            key = f"{name}/{metric}"
            if metric == "time":
                value, reference = ns, timing.median_ns if timing else None
            elif name in heap:
                value, reference = heap[name][metric], budgets[name][metric]
            else:
                cells.append("—")
                continue
            noise = timing.minimum_change(name) if metric == "time" and timing else 0
            change = compare(value, reference, metric, noise=noise)
            delta = change.text + (" ⚠" if change.regression else "")
            if change.regression:
                regressions.append(key)
            if change.regression or change.improvement:
                color = "🔴" if change.regression else "🟢"
                magnitude = abs(value / reference - 1) if reference else math.inf
                row = (f"| `{name}` | {LABELS[metric]} | {display(metric, reference)} | "
                       f"{display(metric, value)} | {display(metric, value - reference, signed=True)} | "
                       f"{color} **{change.text}** |")
                if metric == "time":
                    timing_shifts += 1
                group = warnings if change.regression else savings
                group.append((not name.startswith("index_"), -magnitude, row))
            rows.append(dict(name=key, unit=UNITS[metric], value=value, extra=environment))
            if metric == "time":
                cells.append(f"{ns / 1000:,.2f} ({delta})")
                cells.append(f"{change.threshold / 1000:,.2f}" if timing else "—")
                throughput = meta["throughput"]
                if "Bytes" in throughput:
                    size = throughput["Bytes"]
                    cells.append(f"{size * 1e9 / ns / 2**20:.1f} MiB/s")
                else:
                    size = throughput["Elements"]
                    cells.append(f"{size * 1e9 / ns:,.0f} nodes/s")
            else:
                cells.append(f"{value:,} ({delta})")
        cells.append(f"{heap[name]['bytes'] / size:.2f}" if name in heap else "—")
        details.append("| " + " | ".join(cells) + " |")
    if timings and timing_shifts > len(details) / 2:
        source += " Most timings moved beyond their thresholds. Check runner variance before drawing conclusions."
    highlights(warnings, savings, source)
    print("<details><summary>All timings and heap measurements</summary>\n")
    print("Highlights exceed both the relative and absolute limits. "
          "Time limits also account for variation across five master runs when available.\n")
    print("⚠ Above the advisory limit. **new** means no compatible timing reference.\n")
    print("| Workload | Median µs | Min Δ µs | Throughput | Allocations | Total B | Peak B | B/input unit |")
    print("|---|---:|---:|---:|---:|---:|---:|---:|")
    print(*details, sep="\n")
    print(f"\n{environment}\n\n</details>")
    return rows, regressions


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--history", type=Path)
    parser.add_argument("--base", type=Path, help="Compatible indexing.json from the PR base")
    parser.add_argument("--heap", type=Path, default=Path("target/heap.json"))
    parser.add_argument("--criterion", type=Path, default=Path("target/criterion"))
    parser.add_argument("--output", type=Path, default=Path("target/indexing.json"))
    parser.add_argument("--enforce", action="store_true")
    args = parser.parse_args()
    environment = " ".join([platform.system(), platform.machine(),
                            subprocess.check_output(["rustc", "-V"], text=True).strip(),
                            "release, 20 samples, warmup 1s, measurement 2s"])
    timings = history(args.history.read_text(), environment) if args.history else {}
    source = "Timing vs the median of five compatible master runs."
    if not timings and args.base:
        timings = {row["name"]: Timing(row["value"]) for row in json.loads(args.base.read_text())
                   if row["name"].endswith("/time") and row["extra"] == environment}
        source = (f"Timing vs one compatible PR base run. Loader changes must exceed "
                  f"{LOADER_WARMUP_NS / 1e6:g} ms while history builds.")
    if not timings:
        source = "Timing comparison pending five compatible master runs."
    rows, regressions = report(args.criterion, json.loads(args.heap.read_text()),
                               json.loads(BUDGETS.read_text()), timings, environment, source)
    args.output.write_text(json.dumps(rows, indent=2))
    if args.enforce and regressions:
        raise SystemExit("Over limit: " + ", ".join(regressions))


if __name__ == "__main__":
    main()
