use opentelemetry::{KeyValue, metrics::{Histogram, Meter}};
use std::time::Instant;
use tracing::{Subscriber, field::{Field, Visit}, span::{Attributes, Id, Record}};
use tracing_subscriber::{Layer, layer::Context, registry::LookupSpan};

/// GenAI histograms derived from tracing operations independently of trace sampling.
pub struct GenAiMetrics {
    inference: Histogram<f64>,
    embeddings: Histogram<f64>,
    agent: Histogram<f64>,
    tool: Histogram<f64>,
    retrieval: Histogram<f64>,
    first: Histogram<f64>,
    input: Histogram<u64>,
    output: Histogram<u64>,
    embedded: Histogram<u64>,
}

impl GenAiMetrics {
    #[must_use]
    pub fn new(meter: &Meter) -> Self {
        let seconds = |name| meter.f64_histogram(name).with_unit("s").build();
        let tokens = |name| meter.u64_histogram(name).with_unit("{token}").build();
        Self {
            inference: seconds("gen_ai.client.inference.duration"),
            embeddings: seconds("gen_ai.client.embeddings.duration"),
            agent: seconds("gen_ai.invoke_agent.duration"),
            tool: seconds("gen_ai.execute_tool.duration"),
            retrieval: seconds("gen_ai.retrieval.duration"),
            first: seconds("gen_ai.client.inference.time_to_first_chunk"),
            input: tokens("gen_ai.client.inference.operation.input_tokens"),
            output: tokens("gen_ai.client.inference.operation.output_tokens"),
            embedded: tokens("gen_ai.client.embeddings.operation.input_tokens"),
        }
    }
}

struct Operation {
    start: Instant,
    labels: Vec<KeyValue>,
    input: u64,
    output: u64,
    first: Option<f64>,
}

impl Visit for Operation {
    fn record_debug(&mut self, _: &Field, _: &dyn std::fmt::Debug) {}
    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "gen_ai.operation.name" | "gen_ai.provider.name" | "gen_ai.request.model" |
            "gen_ai.response.model" | "gen_ai.tool.name" | "gen_ai.agent.name" | "error.type" =>
                self.labels.push(KeyValue::new(field.name(),value.to_owned())),
            _ => {}
        }
    }
    fn record_i64(&mut self, field: &Field, value: i64) {
        let Ok(value)=u64::try_from(value) else{return;};
        match field.name() {
            "gen_ai.usage.input_tokens" => self.input=value,
            "gen_ai.usage.output_tokens" => self.output=value,
            _ => {}
        }
    }
    fn record_f64(&mut self, field: &Field, value: f64) {
        if field.name()=="gen_ai.response.time_to_first_chunk" {self.first=Some(value);}
    }
}

impl<S: Subscriber + for<'a> LookupSpan<'a>> Layer<S> for GenAiMetrics {
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_,S>) {
        if !super::gen_ai(attrs.metadata()) || attrs.fields().field("gen_ai.operation.name").is_none() {return;}
        let mut op=Operation{start:Instant::now(),labels:Vec::with_capacity(5),input:0,output:0,first:None};
        attrs.record(&mut op);
        if let Some(span)=ctx.span(id){span.extensions_mut().insert(op);}
    }
    fn on_record(&self,id:&Id,fields:&Record<'_>,ctx:Context<'_,S>) {
        if let Some(span)=ctx.span(id) && super::gen_ai(span.metadata()) && let Some(op)=span.extensions_mut().get_mut::<Operation>() {fields.record(op);}
    }
    fn on_close(&self,id:Id,ctx:Context<'_,S>) {
        let Some(span)=ctx.span(&id) else{return};
        if !super::gen_ai(span.metadata()){return;}
        let Some(op)=span.extensions_mut().remove::<Operation>() else{return};
        let elapsed=op.start.elapsed().as_secs_f64();
        let labels=&op.labels;
        let duration=match labels.first().map(|kv|kv.value.as_str()).as_deref(){
            Some("chat")=>{
                self.input.record(op.input,labels);
                self.output.record(op.output,labels);
                if let Some(first)=op.first {self.first.record(first,labels);}
                &self.inference
            }
            Some("embeddings")=>{self.embedded.record(op.input,labels); &self.embeddings}
            Some("invoke_agent")=>&self.agent,
            Some("execute_tool")=>&self.tool,
            Some("retrieval")=>&self.retrieval,
            _=>return,
        };
        duration.record(elapsed,labels);
    }
}
