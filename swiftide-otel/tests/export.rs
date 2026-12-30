use futures_util::StreamExt as _;
use opentelemetry::{
    Value,
    logs::{AnyValue, LoggerProvider as _},
    metrics::MeterProvider as _,
    trace::{SpanKind, TracerProvider as _},
};
use opentelemetry_sdk::{
    logs::{InMemoryLogExporter, SdkLoggerProvider},
    metrics::{InMemoryMetricExporter, SdkMeterProvider},
    trace::{InMemorySpanExporter, SdkTracerProvider},
};
use swiftide_core::{
    chat_completion::{ChatCompletionResponse, Usage},
    telemetry,
};
use swiftide_otel::{Content, GenAiEvents, GenAiMetrics, OpenTelemetryLayer};
use tracing_subscriber::prelude::*;

#[tokio::test]
async fn streaming_keeps_parent_and_reports_final_usage_once() {
    let exported = InMemorySpanExporter::default();
    let sdk = SdkTracerProvider::builder()
        .with_simple_exporter(exported.clone())
        .build();
    let metrics = InMemoryMetricExporter::default();
    let meters = SdkMeterProvider::builder()
        .with_periodic_exporter(metrics.clone())
        .build();
    let subscriber = tracing_subscriber::registry()
        .with(GenAiMetrics::new(&meters.meter("test")))
        .with(OpenTelemetryLayer::new(sdk.tracer("test")));
    let _subscriber = tracing::subscriber::set_default(subscriber);
    let span = tracing::info_span!("app")
        .in_scope(|| telemetry::model_span("openai", Some("test"), None, true));
    let chunk = ChatCompletionResponse {
        usage: Some(Usage {
            prompt_tokens: 12,
            completion_tokens: 4,
            total_tokens: 16,
            details: None,
        }),
        ..Default::default()
    };
    let mut stream = telemetry::stream(span, async {
        Box::pin(futures_util::stream::iter([
            Ok(ChatCompletionResponse::default()),
            Ok(chunk),
        ])) as swiftide_core::ChatCompletionStream
    })
    .await;
    assert!(stream.next().await.unwrap().is_ok());
    assert!(stream.next().await.unwrap().is_ok());
    assert!(stream.next().await.is_none());
    drop(stream);
    let spans = exported.get_finished_spans().unwrap();
    let model = spans.iter().find(|s| s.name == "chat test").unwrap();
    let parent = spans.iter().find(|s| s.name == "app").unwrap();
    assert_eq!(model.parent_span_id, parent.span_context.span_id());
    assert_eq!(model.span_kind, SpanKind::Client);
    assert!(
        model
            .attributes
            .iter()
            .any(|a| a.key.as_str() == "gen_ai.usage.input_tokens" && a.value == Value::I64(12))
    );
    meters.force_flush().unwrap();
    let data = metrics.get_finished_metrics().unwrap();
    for name in [
        "gen_ai.client.inference.duration",
        "gen_ai.client.inference.time_per_output_chunk",
    ] {
        assert!(
            data.iter()
                .flat_map(opentelemetry_sdk::metrics::data::ResourceMetrics::scope_metrics)
                .flat_map(opentelemetry_sdk::metrics::data::ScopeMetrics::metrics)
                .any(|m| m.name() == name && m.unit() == "s")
        );
    }
}

#[test]
fn content_is_opt_in_redacted_and_structured() {
    let exported = InMemoryLogExporter::default();
    let sdk = SdkLoggerProvider::builder()
        .with_simple_exporter(exported.clone())
        .build();
    let subscriber = tracing_subscriber::registry().with(GenAiEvents(sdk.logger("test")));
    tracing::subscriber::with_default(subscriber, || {
        swiftide_otel::details(
            || panic!("default must not inspect content"),
            None,
            "openai",
            None,
        );
    });
    assert!(exported.get_emitted_logs().unwrap().is_empty());
    let subscriber = tracing_subscriber::registry()
        .with(Content::new(|s| Some(s.replace("secret", "safe"))).with_limit(5))
        .with(GenAiEvents(sdk.logger("test")));
    tracing::subscriber::with_default(subscriber, || {
        swiftide_otel::details(|| Some("secret🦀"), None, "openai", Some("model"));
    });
    let logs = exported.get_emitted_logs().unwrap();
    assert_eq!(logs.len(), 1);
    let log = &logs[0].record;
    assert_eq!(
        log.event_name(),
        Some("gen_ai.client.inference.operation.details")
    );
    assert!(
        log.attributes_iter().any(
            |(k, v)| k.as_str() == "gen_ai.input.messages" && matches!(v, AnyValue::ListAny(_))
        )
    );
    assert!(!format!("{log:?}").contains("secret"));
}

#[tokio::test]
async fn dropping_a_partial_stream_does_not_report_a_model_failure() {
    let exported = InMemorySpanExporter::default();
    let sdk = SdkTracerProvider::builder()
        .with_simple_exporter(exported.clone())
        .build();
    let subscriber =
        tracing_subscriber::registry().with(OpenTelemetryLayer::new(sdk.tracer("test")));
    let _subscriber = tracing::subscriber::set_default(subscriber);
    let span = telemetry::model_span("openai", Some("model"), None, true);
    let stream = telemetry::stream(span, async {
        Box::pin(futures_util::stream::pending()) as swiftide_core::ChatCompletionStream
    })
    .await;
    drop(stream);
    let spans = exported.get_finished_spans().unwrap();
    assert_eq!(spans.len(), 1);
    assert_eq!(spans[0].status, opentelemetry::trace::Status::Unset);
    assert!(
        spans[0]
            .attributes
            .iter()
            .any(|a| a.key.as_str() == "swiftide.cancelled" && a.value == Value::Bool(true))
    );
}

#[tokio::test]
async fn failed_embedding_records_the_class_without_the_response_body() {
    let exported = InMemorySpanExporter::default();
    let sdk = SdkTracerProvider::builder()
        .with_simple_exporter(exported.clone())
        .build();
    let subscriber =
        tracing_subscriber::registry().with(OpenTelemetryLayer::new(sdk.tracer("test")));
    let _subscriber = tracing::subscriber::set_default(subscriber);
    let span = telemetry::model_span("openai", Some("model"), Some(2), false);
    let error =
        swiftide_core::chat_completion::errors::LanguageModelError::transient("sensitive response");
    telemetry::request::<()>(span, async { Err(error) })
        .await
        .unwrap_err();
    let spans = exported.get_finished_spans().unwrap();
    assert_eq!(spans.len(), 1);
    assert!(matches!(
        spans[0].status,
        opentelemetry::trace::Status::Error { .. }
    ));
    assert!(!format!("{spans:?}").contains("sensitive response"));
}

#[test]
fn resumed_invocation_links_to_the_completed_invocation() {
    let exported = InMemorySpanExporter::default();
    let sdk = SdkTracerProvider::builder()
        .with_simple_exporter(exported.clone())
        .build();
    let subscriber = tracing_subscriber::registry()
        .with(tracing_opentelemetry::layer().with_tracer(sdk.tracer("test")));
    tracing::subscriber::with_default(subscriber, || {
        let link = tracing::info_span!("invoke_agent")
            .in_scope(swiftide_otel::InvocationLink::current)
            .unwrap();
        tracing::info_span!("invoke_agent").in_scope(|| link.link_to_current());
    });
    let spans = exported.get_finished_spans().unwrap();
    assert_eq!(spans.len(), 2);
    assert_eq!(spans[1].links.links[0].span_context, spans[0].span_context);
}

#[test]
fn nested_agent_calls_are_counted_once_by_their_immediate_owner() {
    use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};
    let metrics = InMemoryMetricExporter::default();
    let meters = SdkMeterProvider::builder()
        .with_periodic_exporter(metrics.clone())
        .build();
    let subscriber = tracing_subscriber::registry().with(GenAiMetrics::new(&meters.meter("test")));
    let agent = |name: &'static str| {
        tracing::info_span!(target: "swiftide::gen_ai",
        "invoke_agent", gen_ai.operation.name = "invoke_agent", gen_ai.agent.name = name)
    };
    tracing::subscriber::with_default(subscriber, || {
        let _outer = agent("outer").entered();
        drop(telemetry::model_span("openai", Some("test"), None, false));
        let _inner = agent("inner").entered();
        drop(
            tracing::info_span!(target: "swiftide::gen_ai", "tool", gen_ai.operation.name = "execute_tool"),
        );
    });
    meters.force_flush().unwrap();
    let data = metrics.get_finished_metrics().unwrap();
    for (name, owner) in [
        ("gen_ai.invoke_agent.inference_calls", "outer"),
        ("gen_ai.invoke_agent.tool_calls", "inner"),
    ] {
        let metric = data
            .iter()
            .flat_map(opentelemetry_sdk::metrics::data::ResourceMetrics::scope_metrics)
            .flat_map(opentelemetry_sdk::metrics::data::ScopeMetrics::metrics)
            .find(|m| m.name() == name)
            .unwrap();
        let AggregatedMetrics::U64(MetricData::Histogram(histogram)) = metric.data() else {
            panic!("expected a call count histogram");
        };
        assert_eq!(histogram.data_points().count(), 2);
        for point in histogram.data_points() {
            let owns_call = point
                .attributes()
                .any(|a| a.key.as_str() == "gen_ai.agent.name" && a.value.as_str() == owner);
            assert_eq!(point.sum(), u64::from(owns_call));
        }
    }
}
