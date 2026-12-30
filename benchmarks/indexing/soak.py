"""Compare live heap growth across two fresh processes per workload."""
import argparse
import csv
from dataclasses import dataclass
from pathlib import Path

# KiB of extra live heap allowed with ten times as many documents.
# Cache passes are retained until success, so cache growth is reported separately.
LIMITS = {"pipeline": 512, "errors": 32}


@dataclass(frozen=True)
class Sample:
    warm: int
    peak: int
    rss_kib: int


def read_run(path, count):
    with path.open() as samples:
        *inputs, done = csv.DictReader(samples)
    positions = [int(row["sources"]) for row in inputs if row["phase"] == "input"]
    if (done["phase"] != "done" or int(done["sources"]) != count
            or positions != list(range(0, count, count // 16))):
        raise ValueError(f"Incomplete run in {path}")
    live = [int(row["live_bytes"]) for row in inputs[1:]]
    return Sample(live[0], max(live), int(done["peak_kib"]))


def exceeds_limit(mode, growth):
    return mode in LIMITS and growth > LIMITS[mode] * 1024


def report(directory):
    print("\n### Streaming memory\n")
    print("1,024 → 10,240 documents. Only growth in maximum sampled live heap is gated.\n")
    print("| Workload | Warm KiB | Max sampled KiB | Change KiB | Limit KiB | Peak RSS MiB | Result |")
    print("|---|---:|---:|---:|---:|---:|---|")
    failed = False
    for mode in ("pipeline", "errors", "cache"):
        small, large = (read_run(directory / f"{mode}-{n}.csv", n) for n in (1024, 10240))
        growth = large.peak - small.peak
        over = exceeds_limit(mode, growth)
        failed |= over
        result = ("🔴 Fail" if over else "🟢 Pass") if mode in LIMITS else "Reported"
        print(f"| {mode} | {small.warm / 1024:,.0f} → {large.warm / 1024:,.0f} "
              f"| {small.peak / 1024:,.0f} → {large.peak / 1024:,.0f} "
              f"| {growth / 1024:+,.1f} | {LIMITS.get(mode, '—')} "
              f"| {small.rss_kib / 1024:.1f} → {large.rss_kib / 1024:.1f} | {result} |")
    print("\nCache IDs are retained until success. RSS includes allocator overhead.")
    return failed


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args()
    if report(Path("target/soak")) and args.check:
        raise SystemExit("Streaming heap growth exceeded the reviewed limit")
