//! Subscriber support for Swiftide `GenAI` telemetry.
pub use tracing_opentelemetry::OpenTelemetryLayer;

/// Export Swiftide operation spans only. Combine with application targets for upstream parents.
#[must_use]
pub fn gen_ai(metadata: &tracing::Metadata<'_>) -> bool {
    metadata.is_span() && metadata.target() == "swiftide::gen_ai"
}

#[doc(hidden)]
pub mod telemetry;

mod metrics;
pub use metrics::GenAiMetrics;

mod events;
pub use events::{Content, GenAiEvents, details, retrieval_details, tool_details};

/// Preserve array types that cannot be recorded by tracing's primitive field API.
#[doc(hidden)]
pub fn finish_reasons(reasons: impl Iterator<Item = &'static str>) {
    set_finish_reasons(&telemetry::current_model(), reasons);
}

fn set_finish_reasons(span: &tracing::Span, mut reasons: impl Iterator<Item = &'static str>) {
    use tracing_opentelemetry::OpenTelemetrySpanExt as _;
    let Some(first) = reasons.next() else { return };
    if span.is_disabled() {
        return;
    }
    let values = std::iter::once(first)
        .chain(reasons)
        .map(Into::into)
        .collect();
    span.set_attribute(
        "gen_ai.response.finish_reasons",
        opentelemetry::Value::Array(opentelemetry::Array::String(values)),
    );
}

/// Retain a completed invocation's identity across an approval without keeping the span open.
#[derive(Clone, Debug)]
pub struct InvocationLink(opentelemetry::trace::SpanContext);

impl InvocationLink {
    #[must_use]
    pub fn current() -> Option<Self> {
        use opentelemetry::trace::TraceContextExt as _;
        use tracing_opentelemetry::OpenTelemetrySpanExt as _;
        let span = tracing::Span::current();
        if span
            .metadata()
            .is_none_or(|meta| meta.name() != "invoke_agent")
        {
            return None;
        }
        let context = span.context();
        let scoped = context.span();
        let id = scoped.span_context();
        id.is_valid().then(|| Self(id.clone()))
    }
    pub fn link_to_current(self) {
        use tracing_opentelemetry::OpenTelemetrySpanExt as _;
        let span = tracing::Span::current();
        if span
            .metadata()
            .is_some_and(|meta| meta.name() == "invoke_agent")
        {
            span.add_link(self.0);
        }
    }
}
