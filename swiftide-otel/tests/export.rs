use opentelemetry::{Value,logs::{LoggerProvider as _,AnyValue},metrics::MeterProvider as _,trace::{SpanKind,TracerProvider as _}};
use opentelemetry_sdk::{trace::{InMemorySpanExporter,SdkTracerProvider},metrics::{InMemoryMetricExporter,SdkMeterProvider}, logs::{InMemoryLogExporter,SdkLoggerProvider}};
use swiftide_core::{telemetry,chat_completion::{ChatCompletionResponse,Usage}};
use swiftide_otel::{Content,GenAiEvents,GenAiMetrics,OpenTelemetryLayer};
use tracing_subscriber::prelude::*;
use futures_util::StreamExt as _;

#[tokio::test]
async fn streaming_keeps_parent_and_reports_final_usage_once(){
    let exported=InMemorySpanExporter::default();
    let sdk=SdkTracerProvider::builder().with_simple_exporter(exported.clone()).build();
    let metrics=InMemoryMetricExporter::default();
    let meters=SdkMeterProvider::builder().with_periodic_exporter(metrics.clone()).build();
    let subscriber=tracing_subscriber::registry()
        .with(GenAiMetrics::new(&meters.meter("test")))
        .with(OpenTelemetryLayer::new(sdk.tracer("test")));
    let _subscriber=tracing::subscriber::set_default(subscriber);
    let span=tracing::info_span!("app").in_scope(||telemetry::model_span("openai",Some("test"),None,true));
    let chunk=ChatCompletionResponse{usage:Some(Usage{prompt_tokens:12,completion_tokens:4,total_tokens:16,details:None}),..Default::default()};
    let mut stream=telemetry::stream(span,async {Box::pin(futures_util::stream::iter([Ok(chunk)])) as swiftide_core::ChatCompletionStream}).await;
    assert!(stream.next().await.unwrap().is_ok());
    assert!(stream.next().await.is_none());
    drop(stream);
    let spans=exported.get_finished_spans().unwrap();
    let model=spans.iter().find(|s|s.name=="chat test").unwrap();
    let parent=spans.iter().find(|s|s.name=="app").unwrap();
    assert_eq!(model.parent_span_id,parent.span_context.span_id());
    assert_eq!(model.span_kind,SpanKind::Client);
    assert!(model.attributes.iter().any(|a|a.key.as_str()=="gen_ai.usage.input_tokens" && a.value==Value::I64(12)));
    meters.force_flush().unwrap();
    let data=metrics.get_finished_metrics().unwrap();
    assert!(data.iter().flat_map(|d|d.scope_metrics()).flat_map(|s|s.metrics()).any(|m|m.name()=="gen_ai.client.inference.duration" && m.unit()=="s"));
}

#[test]
fn content_is_opt_in_redacted_and_structured(){
    let exported=InMemoryLogExporter::default();
    let sdk=SdkLoggerProvider::builder().with_simple_exporter(exported.clone()).build();
    let subscriber=tracing_subscriber::registry().with(GenAiEvents(sdk.logger("test")));
    tracing::subscriber::with_default(subscriber,||swiftide_otel::details(||panic!("default must not inspect content"),None,"openai",None));
    assert!(exported.get_emitted_logs().unwrap().is_empty());
    let subscriber=tracing_subscriber::registry()
        .with(Content::new(|s|Some(s.replace("secret","safe"))).with_limit(5))
        .with(GenAiEvents(sdk.logger("test")));
    tracing::subscriber::with_default(subscriber,||swiftide_otel::details(||Some("secret🦀"),None,"openai",Some("model")));
    let logs=exported.get_emitted_logs().unwrap();
    assert_eq!(logs.len(),1);
    let log=&logs[0].record;
    assert_eq!(log.event_name(),Some("gen_ai.client.inference.operation.details"));
    assert!(log.attributes_iter().any(|(k,v)|k.as_str()=="gen_ai.input.messages"&&matches!(v,AnyValue::ListAny(_))));
    assert!(!format!("{log:?}").contains("secret"));
}
