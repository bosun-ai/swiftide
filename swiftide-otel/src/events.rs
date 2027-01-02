use opentelemetry::{
    logs::{AnyValue, LogRecord, Logger, Severity},
    trace::TraceContextExt as _,
};
use std::sync::OnceLock;
use tracing::dispatcher::WeakDispatch;
use tracing::{
    Event, Subscriber,
    field::{Field, Visit},
};
use tracing_subscriber::{Layer, layer::Context, registry::LookupSpan};

/// Application opt-in for message excerpts. The redactor must return only text safe for
/// every subscriber in this process, or None to suppress the field.
pub struct Content {
    redact: Box<Redactor>,
    limit: usize,
}

type Redactor = dyn Fn(&str) -> Option<String> + Send + Sync;

impl Content {
    pub fn new(redact: impl Fn(&str) -> Option<String> + Send + Sync + 'static) -> Self {
        Self {
            redact: Box::new(redact),
            limit: 16 * 1024,
        }
    }
    #[must_use]
    pub fn with_limit(mut self, bytes: usize) -> Self {
        self.limit = bytes;
        self
    }

    fn excerpt(&self, text: &str, remaining: &mut usize) -> Option<String> {
        if *remaining == 0 || text.starts_with("data:") {
            return None;
        }
        let mut safe = (self.redact)(text)?;
        safe.truncate(safe.floor_char_boundary(*remaining));
        *remaining -= safe.len();
        Some(safe)
    }
}
impl<S: Subscriber> Layer<S> for Content {}

#[doc(hidden)]
pub fn details<'a>(
    input: impl Fn() -> Option<&'a str>,
    output: Option<&str>,
    provider: &str,
    model: Option<&str>,
) {
    let Some((input, output)) = tracing::dispatcher::get_default(|dispatch| {
        let policy = dispatch.downcast_ref::<Content>()?;
        let mut available = policy.limit;
        let input = input().and_then(|s| policy.excerpt(s, &mut available));
        let output = output.and_then(|s| policy.excerpt(s, &mut available));
        Some((input, output))
    }) else {
        return;
    };
    tracing::event!(name:"gen_ai.client.inference.operation.details",target:"swiftide::events",tracing::Level::DEBUG,
            gen_ai.operation.name="chat",gen_ai.provider.name=provider,gen_ai.request.model=model,
            swiftide.input=input.as_deref(),swiftide.output=output.as_deref());
}

#[doc(hidden)]
pub fn tool_details(name: &str, id: &str, args: Option<&str>, result: Option<&str>) {
    let Some((args, result)) = tracing::dispatcher::get_default(|dispatch| {
        let policy = dispatch.downcast_ref::<Content>()?;
        let mut available = policy.limit;
        Some((
            args.and_then(|s| policy.excerpt(s, &mut available)),
            result.and_then(|s| policy.excerpt(s, &mut available)),
        ))
    }) else {
        return;
    };
    tracing::event!(name:"swiftide.tool.details",target:"swiftide::events",tracing::Level::DEBUG,
        gen_ai.tool.name=name,gen_ai.tool.call.id=id,swiftide.tool.arguments=args.as_deref(),swiftide.tool.result=result.as_deref());
}

#[doc(hidden)]
pub fn retrieval_details<'a, I: Iterator<Item = &'a str>>(query: &str, documents: impl Fn() -> I) {
    let Some((query, docs)) = tracing::dispatcher::get_default(|dispatch| {
        let policy = dispatch.downcast_ref::<Content>()?;
        let mut available = policy.limit;
        let query = policy.excerpt(query, &mut available);
        let mut docs = String::new();
        for doc in documents().take(32) {
            if available == 0 {
                break;
            }
            if !docs.is_empty() {
                docs.push('\n');
                available -= 1;
            }
            if let Some(text) = policy.excerpt(doc, &mut available) {
                docs.push_str(&text);
            }
        }
        Some((query, docs))
    }) else {
        return;
    };
    tracing::event!(name:"swiftide.retrieval.details",target:"swiftide::events",tracing::Level::DEBUG,
        swiftide.retrieval.query=query.as_deref(),swiftide.documents=docs.as_str());
}

/// Bridge Swiftide's named tracing events to structured OpenTelemetry log records.
pub struct GenAiEvents<L> {
    logger: Option<L>,
    dispatch: OnceLock<WeakDispatch>,
}

impl<L> GenAiEvents<L> {
    pub fn new(logger: L) -> Self {
        Self {
            logger: Some(logger),
            dispatch: OnceLock::new(),
        }
    }

    /// Keep the layer registered when log export is configurable. Wrapping
    /// the layer in `Option` skips the dispatch registration needed to resolve
    /// explicit parents, so pass the optional logger here instead.
    pub fn optional<S>(logger: Option<L>) -> impl Layer<S>
    where
        S: Subscriber + for<'a> LookupSpan<'a>,
        L: Logger + Send + Sync + 'static,
    {
        let enabled = logger.is_some();
        Self {
            logger,
            dispatch: OnceLock::new(),
        }
        .with_filter(tracing_subscriber::filter::filter_fn(move |meta| {
            // Parent lookup requires visibility of spans. With no logger
            // this layer must never enable a callsite on its own.
            enabled && (meta.is_span() || meta.target() == "swiftide::events")
        }))
    }
}

impl<S: Subscriber + for<'a> LookupSpan<'a>, L: Logger + Send + Sync + 'static> Layer<S>
    for GenAiEvents<L>
{
    fn on_register_dispatch(&self, dispatch: &tracing::Dispatch) {
        self.dispatch.get_or_init(|| dispatch.downgrade());
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let Some(logger) = &self.logger else { return };
        let meta = event.metadata();
        if meta.target() != "swiftide::events" {
            return;
        }
        let level = match *meta.level() {
            tracing::Level::ERROR => Severity::Error,
            tracing::Level::WARN => Severity::Warn,
            tracing::Level::DEBUG => Severity::Debug,
            _ => Severity::Info,
        };
        if !logger.event_enabled(level, meta.target(), Some(meta.name())) {
            return;
        }
        let mut record = logger.create_log_record();
        record.set_event_name(meta.name());
        record.set_severity_number(level);
        let parent = ctx.event_span(event).and_then(|span| {
            let dispatch = self.dispatch.get()?.upgrade()?;
            tracing_opentelemetry::get_otel_context(&span.id(), &dispatch)
        });
        if let Some(cx) = &parent {
            let span = cx.span();
            let sc = span.span_context();
            if sc.is_valid() {
                record.set_trace_context(sc.trace_id(), sc.span_id(), Some(sc.trace_flags()));
            }
        }
        event.record(&mut Fields(&mut record));
        // The SDK otherwise fills a missing trace ID from the ambient context,
        // even for an explicitly parentless event.
        let _root = event
            .is_root()
            .then(|| opentelemetry::Context::new().attach());
        logger.emit(record);
    }
}

struct Fields<'a, R>(&'a mut R);

fn messages(role: &'static str, text: &str) -> AnyValue {
    let part = AnyValue::Map(Box::new(
        [
            ("type".into(), "text".into()),
            ("content".into(), text.to_owned().into()),
        ]
        .into(),
    ));
    let message = AnyValue::Map(Box::new(
        [
            ("role".into(), role.into()),
            ("parts".into(), AnyValue::ListAny(Box::new(vec![part]))),
        ]
        .into(),
    ));
    AnyValue::ListAny(Box::new(vec![message]))
}

impl<R: LogRecord> Visit for Fields<'_, R> {
    fn record_debug(&mut self, _: &Field, _: &dyn std::fmt::Debug) {}
    fn record_str(&mut self, f: &Field, v: &str) {
        match f.name() {
            "swiftide.input" => self
                .0
                .add_attribute("gen_ai.input.messages", messages("user", v)),
            "swiftide.output" => self
                .0
                .add_attribute("gen_ai.output.messages", messages("assistant", v)),
            name => self.0.add_attribute(name, v.to_owned()),
        }
    }
    fn record_f64(&mut self, f: &Field, v: f64) {
        self.0.add_attribute(f.name(), v);
    }
}
