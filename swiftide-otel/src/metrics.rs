use opentelemetry::{
    KeyValue,
    metrics::{Counter, Histogram, Meter},
};
use std::time::Instant;
use tracing::{
    Subscriber,
    field::{Field, Visit},
    span::{Attributes, Id, Record},
};
use tracing_subscriber::{Layer, layer::Context, registry::LookupSpan};

/// `GenAI` histograms derived from tracing operations independently of trace sampling.
pub struct GenAiMetrics {
    inference: Histogram<f64>,
    embeddings: Histogram<f64>,
    agent: Histogram<f64>,
    tool: Histogram<f64>,
    retrieval: Histogram<f64>,
    first: Histogram<f64>,
    chunk: Histogram<f64>,
    inference_calls: Histogram<u64>,
    tool_calls: Histogram<u64>,
    input: Histogram<u64>,
    output: Histogram<u64>,
    embedded: Histogram<u64>,
    mcp: Histogram<f64>,
    usage: [Counter<u64>; 5],
}

impl GenAiMetrics {
    #[must_use]
    pub fn new(meter: &Meter) -> Self {
        let seconds = |name| {
            meter
                .f64_histogram(name)
                .with_unit("s")
                .with_boundaries((0..14).map(|i| 0.01 * 2_f64.powi(i)).collect())
                .build()
        };
        let tokens = |name| {
            meter
                .u64_histogram(name)
                .with_unit("{token}")
                .with_boundaries((0..14).map(|i| 4_f64.powi(i)).collect())
                .build()
        };
        let calls = |name, unit| {
            meter
                .u64_histogram(name)
                .with_unit(unit)
                .with_boundaries((0..8).map(|i| 2_f64.powi(i)).collect())
                .build()
        };
        Self {
            inference_calls: calls("gen_ai.invoke_agent.inference_calls", "{inference_call}"),
            tool_calls: calls("gen_ai.invoke_agent.tool_calls", "{tool_call}"),
            chunk: seconds("gen_ai.client.inference.time_per_output_chunk"),
            inference: seconds("gen_ai.client.inference.duration"),
            embeddings: seconds("gen_ai.client.embeddings.duration"),
            agent: meter
                .f64_histogram("gen_ai.invoke_agent.duration")
                .with_unit("s")
                .with_boundaries(vec![
                    0.1, 0.2, 0.4, 0.8, 1.6, 3.2, 6.4, 12.8, 25.6, 51.2, 102.4, 204.8, 409.6, 900.,
                    1800., 3600., 7200., 14400., 43200., 86400.,
                ])
                .build(),
            tool: seconds("gen_ai.execute_tool.duration"),
            retrieval: seconds("gen_ai.retrieval.duration"),
            first: seconds("gen_ai.client.inference.time_to_first_chunk"),
            input: tokens("gen_ai.client.inference.operation.input_tokens"),
            output: tokens("gen_ai.client.inference.operation.output_tokens"),
            mcp: meter
                .f64_histogram("mcp.client.operation.duration")
                .with_unit("s")
                .with_boundaries(vec![
                    0.01, 0.02, 0.05, 0.1, 0.2, 0.5, 1., 2., 5., 10., 30., 60., 120., 300.,
                ])
                .build(),
            usage: [
                "gen_ai.client.inference.usage.input_tokens",
                "gen_ai.client.inference.usage.output_tokens",
                "gen_ai.client.inference.usage.cache_read.input_tokens",
                "gen_ai.client.inference.usage.cache_write.input_tokens",
                "gen_ai.client.inference.usage.reasoning.output_tokens",
            ]
            .map(|name| meter.u64_counter(name).with_unit("{token}").build()),
            embedded: tokens("gen_ai.client.embeddings.operation.input_tokens"),
        }
    }
}

struct Operation {
    start: Instant,
    labels: Vec<KeyValue>,
    usage: [Option<u64>; 5],
    audio: [u64; 2],
    first: Option<f64>,
    previous_chunk: Option<Instant>,
    inference_calls: u64,
    tool_calls: u64,
}

impl Visit for Operation {
    fn record_debug(&mut self, _: &Field, _: &dyn std::fmt::Debug) {}
    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "gen_ai.prompt.name"
                if self
                    .labels
                    .iter()
                    .any(|label| label.key.as_str() == "mcp.method.name") =>
            {
                self.labels
                    .push(KeyValue::new(field.name(), value.to_owned()));
            }
            "gen_ai.operation.name"
            | "mcp.method.name"
            | "rpc.status_code"
            | "gen_ai.provider.name"
            | "gen_ai.request.model"
            | "gen_ai.response.model"
            | "gen_ai.tool.name"
            | "gen_ai.agent.name"
            | "error.type" => {
                if field.name() == "error.type"
                    && self
                        .labels
                        .iter()
                        .any(|label| label.key.as_str() == "error.type")
                {
                    return;
                }
                self.labels
                    .push(KeyValue::new(field.name(), value.to_owned()));
            }
            _ => {}
        }
    }
    fn record_i64(&mut self, field: &Field, value: i64) {
        let Ok(value) = u64::try_from(value) else {
            return;
        };
        match field.name() {
            "swiftide.audio.input_tokens" => self.audio[0] = value,
            "swiftide.audio.output_tokens" => self.audio[1] = value,
            "gen_ai.usage.input_tokens" => self.usage[0] = Some(value),
            "gen_ai.usage.output_tokens" => self.usage[1] = Some(value),
            "gen_ai.usage.cache_read.input_tokens" => self.usage[2] = Some(value),
            "gen_ai.usage.cache_write.input_tokens" => self.usage[3] = Some(value),
            "gen_ai.usage.reasoning.output_tokens" => self.usage[4] = Some(value),
            _ => {}
        }
    }
    fn record_f64(&mut self, field: &Field, value: f64) {
        if field.name() == "gen_ai.response.time_to_first_chunk" {
            self.first = Some(value);
        }
    }
}

impl<S: Subscriber + for<'a> LookupSpan<'a>> Layer<S> for GenAiMetrics {
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        if !super::gen_ai(attrs.metadata())
            || (attrs.fields().field("gen_ai.operation.name").is_none()
                && attrs.fields().field("mcp.method.name").is_none())
        {
            return;
        }
        let mut op = Operation {
            start: Instant::now(),
            labels: Vec::with_capacity(6),
            usage: [None; 5],
            audio: [0; 2],
            first: None,
            previous_chunk: None,
            inference_calls: 0,
            tool_calls: 0,
        };
        attrs.record(&mut op);
        if let Some(span) = ctx.span(id) {
            // Only the nearest invocation owns this call, including calls that fail.
            let name = attrs.metadata().name();
            if matches!(name, "chat" | "tool")
                && let Some(agent) = span.scope().skip(1).find(|parent| {
                    super::gen_ai(parent.metadata()) && parent.name() == "invoke_agent"
                })
                && let Some(parent) = agent.extensions_mut().get_mut::<Operation>()
            {
                if name == "chat" {
                    parent.inference_calls += 1;
                } else {
                    parent.tool_calls += 1;
                }
            }
            span.extensions_mut().insert(op);
        }
    }
    fn on_record(&self, id: &Id, fields: &Record<'_>, ctx: Context<'_, S>) {
        if let Some(span) = ctx.span(id)
            && super::gen_ai(span.metadata())
            && let Some(op) = span.extensions_mut().get_mut::<Operation>()
        {
            fields.record(op);
        }
    }
    fn on_event(&self, event: &tracing::Event<'_>, ctx: Context<'_, S>) {
        if event.metadata().target() == "swiftide::metrics::chunk"
            && let Some(span) = ctx.event_span(event)
            && let Some(op) = span.extensions_mut().get_mut::<Operation>()
        {
            let now = Instant::now();
            if let Some(previous) = op.previous_chunk.replace(now) {
                self.chunk
                    .record(now.duration_since(previous).as_secs_f64(), &op.labels);
            }
        }
    }

    fn on_close(&self, id: Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(&id) else { return };
        if !super::gen_ai(span.metadata()) {
            return;
        }
        let Some(mut op) = span.extensions_mut().remove::<Operation>() else {
            return;
        };
        let elapsed = op.start.elapsed().as_secs_f64();
        let labels = &mut op.labels;
        if labels.iter().any(|kv| kv.key.as_str() == "mcp.method.name") {
            if span.name() == "tool" {
                self.tool.record(elapsed, labels);
            }
            labels.retain(|label| label.key.as_str() != "gen_ai.agent.name");
            self.mcp.record(elapsed, labels);
            return;
        }
        let duration = match labels
            .iter()
            .find(|kv| kv.key.as_str() == "gen_ai.operation.name")
            .map(|kv| kv.value.as_str())
            .as_deref()
        {
            Some("chat") => {
                // Audio is a contribution to the total. Never infer the remaining modality.
                for (i, counter) in self.usage[..4].iter().enumerate() {
                    let Some(total) = op.usage[i] else { continue };
                    let audio = op
                        .audio
                        .get(i)
                        .copied()
                        .filter(|n| *n <= total)
                        .unwrap_or_default();
                    for (modality, count) in [("audio", audio), ("unknown", total - audio)] {
                        if count > 0 {
                            labels.push(KeyValue::new("gen_ai.token.modality", modality));
                            counter.add(count, labels);
                            labels.pop();
                        }
                    }
                }
                if let Some(reasoning) = op.usage[4].filter(|n| *n > 0) {
                    self.usage[4].add(reasoning, labels);
                }
                // GenAI v0.1.0 uses zero for operation histograms without
                // reported usage, including failures. Counters above omit them.
                self.input.record(op.usage[0].unwrap_or_default(), labels);
                self.output.record(op.usage[1].unwrap_or_default(), labels);
                if let Some(first) = op.first {
                    self.first.record(first, labels);
                }
                &self.inference
            }
            Some("embeddings") => {
                // The same zero-sample rule applies to embedding operations.
                self.embedded
                    .record(op.usage[0].unwrap_or_default(), labels);
                &self.embeddings
            }
            Some("invoke_agent") => {
                self.inference_calls.record(op.inference_calls, labels);
                self.tool_calls.record(op.tool_calls, labels);
                &self.agent
            }
            Some("execute_tool") => &self.tool,
            Some("retrieval") => &self.retrieval,
            _ => return,
        };
        duration.record(elapsed, labels);
    }
}
