"""Summarize fresh-process indexing memory samples."""
import csv
from pathlib import Path


def summarize(path):
    with path.open() as samples:
        *inputs, done = csv.DictReader(samples)
    if done["phase"] != "done" or len(inputs) < 16:
        raise ValueError(f"Incomplete run in {path}")
    warm = int(inputs[1]["live_bytes"])
    peak = max(int(row["live_bytes"]) for row in inputs[1:])
    rss = int(done["peak_kib"]) / 1024
    return f"| {path.stem} | {warm / 1024:,.0f} | {peak / 1024:,.0f} | {rss:.1f} |"


if __name__ == "__main__":
    print("\n### Streaming memory\n")
    print("| Workload and inputs | Warm heap KiB | Max sampled heap KiB | Peak RSS MiB |")
    print("|---|---:|---:|---:|")
    for mode in ("pipeline", "errors", "cache"):
        for count in (1024, 10240):
            print(summarize(Path(f"target/soak/{mode}-{count}.csv")))
    print("\nCache IDs are retained until success. RSS includes allocator overhead.")
