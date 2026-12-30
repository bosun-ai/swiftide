# Indexing performance

Run from the workspace root with stable Rust and Python 3.10 or later. Once
dependencies are cached, the suite runs offline without Docker, API keys or a model.
The separate FastEmbed example is available via
`cargo bench -p benchmarks --bench index-readme-local` and may download a model.

## Reproduce the CI report

```sh
cargo test --locked --release -p indexing-benchmarks
python3 -B -m unittest discover benchmarks/indexing
cargo bench --locked -p indexing-benchmarks --bench indexing -- \
  --warm-up-time 1 --measurement-time 2 --sample-size 20
cargo run --locked --release -p indexing-benchmarks --bin indexing-heap > target/heap.json
git show origin/gh-pages:dev/bench/data.js > target/history.js
python3 benchmarks/indexing/compare.py --history target/history.js
```

Omit the last Git command and the history flag for a heap-only comparison
with current timings. Use a full timing run before generating the report.
Criterion stores plots under `target/criterion/report/index.html`.
The GitHub Actions summary and downloadable indexing artifact include timings,
heap counters, the measured revision and environment. Only master pushes publish
the new Indexing v1 series on the existing benchmark dashboard.

Each timing compares the median per iteration to the median of the last five
master medians for that workload, OS, architecture, toolchain and CI settings.
While that history builds, PRs can reuse an existing indexing artifact from
the exact base SHA with matching settings. Pass its `indexing.json` to `--base`
to reproduce this comparison. With neither reference, timing shows **new**.

The comment highlights increases and decreases only when they exceed both
limits below. The **Min Δ µs** column shows the smallest time difference a
change must exceed for that workload, including the allowance for variability.
The eight highlights reserve space for warnings and savings, prioritizing
full pipelines. If most timings shift beyond the threshold, check runner
variance before attributing the difference to the PR.
Expand the table for all measurements, including smaller changes.

![Example report from a prompt optimization](report.png)

Keep the group version in the workflow and comparison script in sync when changing fixture
semantics. The old loader and README measurements skipped the async work and
are excluded from the new series.

## What gets measured

Fixtures contain repeated 1 KiB Markdown sections with UTF-8 text. Loading reads
one 1 MiB file or 100 small files with a warm filesystem cache. Both chunkers
process 64 KiB and 1 MiB. Preparation compares plain nodes with eight metadata
fields in combined and per-field mode. Embedding and storage use 257 nodes so
batches of 32 and 256 end with one item. The fake model emits 384 floats per
input, measuring Swiftide and vector allocation costs without inference.

The pass-through pipeline processes 1,000 nodes with a consuming sink. The full
pipeline reads eight 32 KiB files, chunks, embeds in batches of 32 and stores 256
nodes in fresh memory storage. Timing covers one and four workers. Heap runs
use a current-thread runtime in a fresh process for each serial workload.
Runtime initialization, file creation and input cloning happen before measurement.
Peak tracks live allocations made during the operation, excluding the existing
input and runtime. It does not measure process RSS. The final column divides
total allocated bytes by input bytes for MiB/s rows and by nodes for nodes/s rows.

## Coverage and PR feedback

For indexing changes, one GitHub Actions comment follows the latest commit on
same-repository PRs. Forks and Dependabot get the read-only workflow summary.
The workflow filters on indexing sources, tree-sitter integrations, shared node,
metadata and prompt code, the toolchain and the suite itself. Changes only to
unrelated crates, root lockfiles or benchmark documentation skip PR reporting.

The suite also measures node IDs and fan-out, sparse vectors, Rust and PHP
chunking, COBOL symbol extraction, Oracle Forms XML parsing, Rust symbol
extraction, outlines, compression, titles, summaries, keywords
and text/code Q&A. A local prompt client renders the real templates and returns
a fixed response. Tree-sitter uses native code, so dhat captures only the
Rust allocator portion of those workloads.

Pipeline cases isolate cache hits and misses, splitting and merging, expansion
and filtering, plus failed transformations followed by batch storage. Three composite workloads cover more complex paths.

- `index_repository` routes Rust and Markdown to separate chunkers and Q&A
  transformers, merges, embeds, adds metadata and persists the resulting nodes.
- `index_docs` routes PHP, simple HTML, Markdown and text through four branches,
  merges, embeds and stores them. The HTML step handles only the fixture tags.
- `graph_fanout` expands each input twice and keeps half the resulting children
  in a third chunking stage. It measures pipeline work without a graph database.

Cache probes calculate node IDs and simulate hits or misses. Misses verify that
the pipeline records one cache write per source after successful storage.
Throughput for these cases counts source nodes. All fixtures are synthetic.

## Investigate a change

```sh
cargo bench -p indexing-benchmarks --bench indexing -- text_large --save-baseline before
# Repeat after changing the implementation
cargo bench -p indexing-benchmarks --bench indexing -- text_large --baseline before
cargo run --release -p indexing-benchmarks --bin indexing-heap -- --scenario text_large
(cd target && release/indexing-heap --scenario text_large --profile)
```

Open `target/dhat-text_large.json` in Valgrind's DHAT viewer. For more detailed
stacks, rebuild with `CARGO_PROFILE_RELEASE_DEBUG=1`. For CPU samples on Linux
with cargo-flamegraph and perf installed, run
`cargo flamegraph -p indexing-benchmarks --bench indexing -- --bench text_large --profile-time 10`.
Keep instrumented runs separate from timing comparisons.

## Review budgets

The initial Git values came from five release runs on x86_64 Linux with Rust
1.97.1. To propose an update, repeat the heap command on a clean revision,
check variance and explain why each changed value is justified. Copy the
reviewed values into `baselines.json` and include the diff for review. CI never
updates budgets.

| Metric | Relative limit | Absolute limit per workload |
|---|---:|---:|
| Median time | 15% | 50 µs |
| Allocations | 2% | 8 allocations |
| Total allocated | 3% | 4 KiB |
| Peak heap | 5% | 1 KiB |

These are initial review thresholds. A zero heap budget always flags new
allocations. The percentages in the full table use the original reference even
when a change falls below a limit. Green heap rows show room below a reviewed
budget, which can include savings already present on master.

For timings, use the largest of the relative limit, the absolute limit and
three times the median absolute deviation (MAD) of the five compatible master
medians. MAD is the median distance from the median. It reduces the influence
of a single unusual run. For example, 800, 900, 1,000, 1,100 and 9,000 µs give
a median of 1,000 µs and a MAD of 100 µs. A change must exceed 300 µs to be
highlighted. Use this estimate to decide which changes to investigate.

With only a matching base artifact, `load_large` and `load_many` use a
provisional 1 ms absolute limit. The same source took 0.72 and 1.48 ms
to load 100 files on two CI runners. Once five master runs are available,
the same rule as for other timings applies, even if MAD is zero.

Use `--enforce` locally to test the limits.
These timing and fixed-input heap limits remain advisory in CI. After ten master runs and repeated
unchanged runs, calibrate each metric before enabling gates in a separate PR.
Confirm timing regressions with a second run and keep noisy cases advisory.

### Streaming memory

Run `cargo run --locked --release -p indexing-benchmarks --bin indexing-soak -- pipeline 10240`.
Use `errors` for 50% filtered failures or `cache` for unique cache misses.
Each process generates documents lazily and checks output and cache write counts.
The pipeline produces four chunks per document, embeds 32 at a time and stores
one at a time. At each sample, four times sources minus outputs gives the
number of outstanding chunks. The sink discards results.

CI compares 1,024 and 10,240 documents. Warm heap is live allocator bytes
after reading the first sixteenth of the input. The maximum excludes startup
and the final drain. Sampling can miss transient spikes. Linux peak RSS covers
the whole process including final cache writes and allocator reuse. Download
the indexing artifact for CSVs including the final sample after completion.

Run `python3 benchmarks/indexing/soak.py --check` with the six CSVs in
`target/soak` to reproduce the CI decision. The check runs after artifact
upload so failures still have a report. It compares the maximum sampled
live heap at 10× input against the smaller run. The pipeline allows an
extra 512 KiB for scheduling and batch occupancy (local change about 80 KiB).
Filtered errors allow 32 KiB (local change under 1 KiB). The old behavior
added about 75 MiB and 119 KiB respectively. RSS, timing and cache growth
remain advisory. The cache keeps IDs until all children finish successfully.
