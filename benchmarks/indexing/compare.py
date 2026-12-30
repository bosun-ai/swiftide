"""Combine Criterion and dhat results for GitHub Pages and the job summary."""
import argparse
import json
import math
import platform
import subprocess
from pathlib import Path
from statistics import median

GROUP = "Indexing v1"
LIMITS = {"time": 15, "allocations": 2, "bytes": 3, "peak": 5}
UNITS = {"time": "ns", "allocations": "allocations", "bytes": "B", "peak": "B"}
BUDGETS = Path(__file__).with_name("baselines.json")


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
    return {key: median(values[-5:]) for key, values in samples.items() if len(values) >= 5}


def compare(value, reference, limit, *, heap=False):
    if type(value) not in (int, float) or not math.isfinite(value) or value < 0 or (not heap and value == 0):
        raise ValueError(f"Invalid measurement {value}")
    if reference is None:
        return "new", False
    if not math.isfinite(reference) or reference < 0 or (not heap and reference == 0):
        raise ValueError(f"Invalid baseline {reference}")
    if reference == 0:
        return ("new allocation ⚠", True) if value else ("unchanged", False)
    exceeded = value * 100 > reference * (100 + limit)
    delta = (value - reference) * 100 / reference
    return f"{delta:+.1f}%" + (" ⚠" if exceeded else ""), exceeded


LABELS = {"time": "Median time", "allocations": "Allocations", "bytes": "Allocated", "peak": "Peak heap"}


def display(metric, value):
    if metric == "time":
        return f"{value / 1000:,.2f} µs"
    return f"{value:,}" + ("" if metric == "allocations" else " B")


def highlights(warnings, savings, source):
    print("## Indexing performance\n")
    print(f"Heap vs reviewed Git budgets. {source}\n")
    if not warnings and not savings:
        print("No changes beyond the advisory thresholds.\n")
        return
    print("| Workload | Metric | Reference | Current | Change |")
    print("|---|---|---:|---:|---:|")
    # Reserve room for each direction when many timings move together.
    red = min(len(warnings), max(4, 8 - len(savings)))
    for _, _, row in sorted(warnings)[:red] + sorted(savings)[:8 - red]:
        print(row)
    print(f"\n🟢 Improvements **{len(savings)}** · 🔴 Above the advisory limit **{len(warnings)}**"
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
        for metric, limit in LIMITS.items():
            key = f"{name}/{metric}"
            if metric == "time":
                value, reference = ns, timings.get(key)
            elif name in heap:
                value, reference = heap[name][metric], budgets[name][metric]
            else:
                cells.append("—")
                continue
            delta, exceeded = compare(value, reference, limit, heap=metric != "time")
            if exceeded:
                regressions.append(key)
            if reference is not None and (exceeded or value * 100 < reference * (100 - limit)):
                color = "🔴" if exceeded else "🟢"
                magnitude = abs(value / reference - 1) if reference else math.inf
                row = (f"| `{name}` | {LABELS[metric]} | {display(metric, reference)} | "
                       f"{display(metric, value)} | {color} **{delta.removesuffix(' ⚠')}** |")
                if metric == "time":
                    timing_shifts += 1
                group = warnings if exceeded else savings
                group.append((not name.startswith("index_"), -magnitude, row))
            rows.append(dict(name=key, unit=UNITS[metric], value=value, extra=environment))
            if metric == "time":
                cells.append(f"{ns / 1000:,.2f} ({delta})")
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
        source += f" Most timings moved by over {LIMITS['time']}%. Check runner variance before drawing conclusions."
    highlights(warnings, savings, source)
    print("<details><summary>All timings and heap measurements</summary>\n")
    print("⚠ Above the advisory limit. **new** means no compatible timing reference.\n")
    print("| Workload | Median µs | Throughput | Allocations | Total B | Peak B | B/input unit |")
    print("|---|---:|---:|---:|---:|---:|---:|")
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
        timings = {row["name"]: row["value"] for row in json.loads(args.base.read_text())
                   if row["name"].endswith("/time") and row["extra"] == environment}
        source = "Timing vs one compatible PR base run while master history builds."
    if not timings:
        source = "Timing comparison pending five compatible master runs."
    rows, regressions = report(args.criterion, json.loads(args.heap.read_text()),
                               json.loads(BUDGETS.read_text()), timings, environment, source)
    args.output.write_text(json.dumps(rows, indent=2))
    if args.enforce and regressions:
        raise SystemExit("Over limit: " + ", ".join(regressions))


if __name__ == "__main__":
    main()
