# Inspect Swiftide operations with OpenTelemetry

Enable the `otel` feature on `swiftide` to compile the GenAI instrumentation. If you use individual crates, enable `otel` on each producer you need. With the feature off, ordinary Rust `tracing` diagnostics remain available. Applications choose the subscriber, sampling policy, resource,
exporters and shutdown timing. The [standalone applications](../otel_setup.rs) share a working
OTLP/HTTP configuration. No exporter runs just because you enable a Cargo feature.

## Local walkthrough

Start Grafana, Tempo, Loki, Prometheus and the collector together.

```sh
docker run --rm -d --name swiftide-genai -p 127.0.0.1:13000:3000 \
  -p 127.0.0.1:14318:4318 grafana/otel-lgtm:0.11.10
export OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:14318
```

Set `OPENAI_API_KEY`, optionally `OPENAI_BASE_URL` and `OPENAI_MODEL`. The examples make real,
potentially billable calls. Use public input and a disposable output file for the release agent.
Follow the [docs-qa prerequisites](../docs-qa/README.md) for Qdrant and local embedding models.

```sh
cargo run -p release-notes-agent -- --trace --since v0.35.1 --output DEMO_NOTES.md
cargo run -p docs-qa -- --trace index swiftide-agents-contrib/README.md
cargo run -p docs-qa -- --trace ask "What tools does swiftide-agents-contrib provide?"
cargo run -p docs-qa -- --trace eval --out /tmp/answers.json
```

In [Grafana Explore](http://localhost:13000/explore), select Tempo, then run
`{ span.gen_ai.operation.name = "invoke_agent" }` or `{ name = "query_pipeline.query" }`.
Open the trace and expand an inference span to inspect token counts, provider and latency.
Look for parallel tool calls under the same step. An approval ends one agent invocation and
resuming starts another with a link to the previous invocation when using the otel feature. Select Loki and query `{service_name="docs-qa"}` to see evaluation
scores and their trace IDs. Import [dashboard.json](dashboard.json) for metrics. The panels
show peak cumulative readings in the selected window, intended for a single local test run.
Restarting a process can reset a counter.

For a real MCP server, install the [test SDK](../../swiftide-agents/src/mcp/interop.rs) into
`MCP_TEST_DIR` and set `OPENAI_API_KEY`, `OPENAI_BASE_URL` and `OPENAI_MODEL`. This test requires all three.
For example, with the public OpenAI endpoint and a key already exported, run

```sh
export OPENAI_BASE_URL=https://api.openai.com/v1
export OPENAI_MODEL=gpt-4.1-mini
cargo test -p release-notes-agent --test mcp_observability -- --ignored
```

The test checks the invoice calculation and payment terms. Expand the invoice agent's tool spans
to see `mcp.method.name` on each tool. Direct MCP client calls have separate client spans. Stop the local stack with `docker stop swiftide-genai`.

## Use an existing subscriber

Enable Swiftide's `otel` feature. Compose the layers once when the application starts.
Use matching versions of `opentelemetry` and `opentelemetry_sdk` (0.33) with
`tracing-opentelemetry` (0.34). The following assumes configured providers.

```rust
use opentelemetry::{logs::LoggerProvider as _, metrics::MeterProvider as _, trace::TracerProvider as _};
use swiftide::otel::{GenAiEvents, GenAiMetrics, OpenTelemetryLayer, gen_ai};
use tracing_subscriber::prelude::*;

let spans = OpenTelemetryLayer::new(traces.tracer("my-app"))
    .with_filter(tracing_subscriber::filter::filter_fn(|m| {
        gen_ai(m) || (m.is_span() && m.target().starts_with("my_app"))
    }));
tracing_subscriber::registry()
    .with(spans)
    .with(GenAiMetrics::new(&metrics.meter("swiftide")))
    .with(GenAiEvents::new(logs.logger("swiftide")))
    .init();
```

For runtime configuration, use `.with(GenAiEvents::optional(logger))` with an
`Option<Logger>`. Wrapping the layer itself in `Option` skips the subscriber registration
needed to associate events with their parent spans.

If the application already installs a trace layer, extend its filter to include Swiftide.
Keep application parent spans enabled. Set incoming W3C context on the application span with
`OpenTelemetrySpanExt::set_parent`. Install metric and event layers separately from trace
sampling. Flush providers before exit, especially in short-lived commands.

Swiftide defaults to `NO_CONTENT`. Adding the content layer opts into event excerpts
(`EVENT_ONLY`). The [GenAI content conventions](https://github.com/open-telemetry/semantic-conventions-genai/blob/v0.1.0/docs/gen-ai/gen-ai-spans.md#content-capture-configuration)
also specify `SPAN_ONLY` and `SPAN_AND_EVENT`. Swiftide does not support these modes yet.
The [Rust span value API](https://docs.rs/opentelemetry/0.33.1/opentelemetry/enum.Value.html)
cannot express the nested message maps required by the schema. The logs API supports them.
Configure capture in code. Swiftide does not read `OTEL_INSTRUMENTATION_GENAI_CAPTURE_CONTENT`.

The trace filter selects metadata only. For optional excerpts add
`swiftide::otel::Content::new(redact)` as another layer. Supply a function taking `&str`
and returning `Option<String>` that removes sensitive material or returns `None`.
Only return text safe for all subscribers. The default 16 KiB budget applies to the combined
redacted fields per event. Use `.with_limit(bytes)` to change it. Other application or
dependency logs, including legacy Langfuse output, have their own filtering rules.

## Coverage and migration

The target is [GenAI v0.1.0](https://github.com/open-telemetry/semantic-conventions-genai/releases/tag/v0.1.0).
These conventions are under development. The table describes this implementation.

| Operation | Signals and limits |
| --- | --- |
| Inference | Client span, request model, streaming, reported tokens, cache and reasoning counts, duration, first chunk and subsequent chunk intervals, token counters and histograms. Provider response fields vary. OpenAI-compatible endpoints use the client protocol identity. |
| Content | Opt-in latest plain user text and assistant reply on non-streaming chat as structured inference details log attributes. The Rust span API cannot represent nested message maps. Tool excerpts use a Swiftide event after hooks. Retrieval excerpts use Swiftide fields. |
| Agent and tool | Internal invocation, step and tool spans, tool call IDs, stop and approval metadata, inference and tool call counts, durations and exception events. Tool duration ends at execution completion, before ordered hooks and history writes. |
| MCP | Client spans for list, get, read and call operations, plus operation duration. |
| Pipelines | Indexing and query stages, retrieval count and duration, dense and sparse embeddings, reranking and scoring events. |
| Tasks | Swiftide run, resume and branch spans. |

Per-operation token histograms include a zero sample when usage is unavailable, as specified for
[inference](https://github.com/open-telemetry/semantic-conventions-genai/blob/v0.1.0/docs/gen-ai/gen-ai-token-metrics.md)
and [embeddings](https://github.com/open-telemetry/semantic-conventions-genai/blob/v0.1.0/docs/gen-ai/client-embeddings.md).
Usage counters only include positive reported counts. Reported audio tokens use the `audio` modality. The remainder uses `unknown` when its modality is unavailable.
Time to first chunk and subsequent intervals exclude empty events, usage updates and local snapshots.

The Langfuse layer and feature remain available for compatibility and are deprecated.
Remove the `langfuse` feature and `LangfuseLayer` from your subscriber, enable `otel`, and
configure your OTLP destination. To keep Langfuse, route traces to its OTLP endpoint through
your collector. Keep credentials in the collector's secret configuration. Existing `metrics-rs`
recorders continue to work independently.

Run `cargo test -p swiftide-otel` for SDK assertions and
`cargo bench -p swiftide-otel --bench operations` for subscriber overhead with in-memory aggregation and no network I/O.
