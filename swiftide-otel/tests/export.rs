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
use swiftide_core::chat_completion::{ChatCompletionResponse, Usage};
use swiftide_otel::telemetry;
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
        let chunks = futures_util::stream::iter([
            Ok(ChatCompletionResponse::default()),
            Ok(ChatCompletionResponse::default()),
        ])
        .inspect(|_| telemetry::received_chunk());
        let snapshot = futures_util::stream::once(async { Ok(chunk) });
        Box::pin(chunks.chain(snapshot)) as swiftide_core::ChatCompletionStream
    })
    .await;
    assert!(stream.next().await.unwrap().is_ok());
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
    for metric in data
        .iter()
        .flat_map(opentelemetry_sdk::metrics::data::ResourceMetrics::scope_metrics)
        .flat_map(opentelemetry_sdk::metrics::data::ScopeMetrics::metrics)
    {
        use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};
        if let AggregatedMetrics::U64(MetricData::Sum(sum)) = metric.data() {
            for point in sum.data_points() {
                assert!(point.value() > 0);
                assert!(
                    point
                        .attributes()
                        .any(|a| a.key.as_str() == "gen_ai.token.modality"
                            && a.value.as_str() == "unknown")
                );
            }
        }
    }
    for name in [
        "gen_ai.client.inference.time_to_first_chunk",
        "gen_ai.client.inference.duration",
        "gen_ai.client.inference.time_per_output_chunk",
    ] {
        use opentelemetry_sdk::metrics::data::{
            AggregatedMetrics, MetricData, ResourceMetrics, ScopeMetrics,
        };
        let metric = data
            .iter()
            .flat_map(ResourceMetrics::scope_metrics)
            .flat_map(ScopeMetrics::metrics)
            .find(|m| m.name() == name)
            .unwrap();
        assert_eq!(metric.unit(), "s");
        let AggregatedMetrics::F64(MetricData::Histogram(histogram)) = metric.data() else {
            panic!("expected duration histogram");
        };
        assert_eq!(
            histogram
                .data_points()
                .map(opentelemetry_sdk::metrics::data::HistogramDataPoint::count)
                .sum::<u64>(),
            1
        );
    }
}

#[test]
fn content_is_opt_in_redacted_and_structured() {
    let exported = InMemoryLogExporter::default();
    let sdk = SdkLoggerProvider::builder()
        .with_simple_exporter(exported.clone())
        .build();
    let subscriber = tracing_subscriber::registry().with(GenAiEvents::new(sdk.logger("test")));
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
        .with(GenAiEvents::new(sdk.logger("test")));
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
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    let cancelled = std::time::SystemTime::now();
    drop(stream);
    let spans = exported.get_finished_spans().unwrap();
    assert_eq!(spans.len(), 1);
    assert!(spans[0].end_time >= cancelled);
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
    let duration = data
        .iter()
        .flat_map(opentelemetry_sdk::metrics::data::ResourceMetrics::scope_metrics)
        .flat_map(opentelemetry_sdk::metrics::data::ScopeMetrics::metrics)
        .find(|m| m.name() == "gen_ai.invoke_agent.duration")
        .unwrap();
    let AggregatedMetrics::F64(MetricData::Histogram(hist)) = duration.data() else {
        panic!("expected agent duration histogram")
    };
    let point = hist.data_points().next().unwrap();
    assert_eq!(point.bounds().next(), Some(0.1));
    assert_eq!(point.bounds().last(), Some(86400.0));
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

#[test]
fn unknown_usage_counts_an_operation_without_incrementing_usage_counters() {
    use opentelemetry_sdk::metrics::data::{
        AggregatedMetrics, MetricData, ResourceMetrics, ScopeMetrics,
    };
    let metrics = InMemoryMetricExporter::default();
    let meters = SdkMeterProvider::builder()
        .with_periodic_exporter(metrics.clone())
        .build();
    let subscriber = tracing_subscriber::registry().with(GenAiMetrics::new(&meters.meter("test")));
    tracing::subscriber::with_default(subscriber, || {
        drop(telemetry::model_span("openai", Some("test"), None, false));
        drop(telemetry::model_span(
            "fastembed",
            Some("test"),
            Some(1),
            false,
        ));
    });
    meters.force_flush().unwrap();
    let data = metrics.get_finished_metrics().unwrap();
    let mut samples = 0;
    for metric in data
        .iter()
        .flat_map(ResourceMetrics::scope_metrics)
        .flat_map(ScopeMetrics::metrics)
    {
        assert!(!metric.name().contains(".usage."));
        if let AggregatedMetrics::U64(MetricData::Histogram(histogram)) = metric.data() {
            for point in histogram.data_points() {
                samples += point.count();
                assert_eq!(point.sum(), 0);
            }
        }
    }
    assert_eq!(samples, 3);
}

#[tokio::test]
async fn nested_provider_spans_do_not_steal_stream_metadata_or_recovered_usage() {
    let exported = InMemorySpanExporter::default();
    let sdk = SdkTracerProvider::builder()
        .with_simple_exporter(exported.clone())
        .build();
    let subscriber =
        tracing_subscriber::registry().with(OpenTelemetryLayer::new(sdk.tracer("test")));
    let _subscriber = tracing::subscriber::set_default(subscriber);
    let span = telemetry::model_span("mistral", Some("test"), None, true);
    let mut stream = telemetry::stream(span, async {
        Box::pin(futures_util::stream::once(async {
            let _nested = tracing::info_span!("stream").entered();
            telemetry::current_model().record("gen_ai.response.id", "response-1");
            telemetry::record_usage(&Usage {
                prompt_tokens: 9,
                ..Default::default()
            });
            Err(
                swiftide_core::chat_completion::errors::LanguageModelError::transient(
                    "broken frame",
                ),
            )
        })) as swiftide_core::ChatCompletionStream
    })
    .await;
    assert!(stream.next().await.unwrap().is_err());
    drop(stream);
    let spans = exported.get_finished_spans().unwrap();
    let model = spans.iter().find(|s| s.name == "chat test").unwrap();
    assert!(model.attributes.iter().any(|a| a.key.as_str() == "gen_ai.response.id" && a.value == Value::from("response-1")));
    assert!(
        model
            .attributes
            .iter()
            .any(|a| a.key.as_str() == "gen_ai.usage.input_tokens" && a.value == Value::I64(9))
    );
    assert!(
        !model
            .attributes
            .iter()
            .any(|a| a.key.as_str() == "gen_ai.response.time_to_first_chunk")
    );
}

#[tokio::test]
async fn content_policy_sees_only_the_latest_user_turn() {
    use swiftide_core::chat_completion::{ChatMessage, ChatMessageContentPart};
    let subscriber = tracing_subscriber::registry().with(Content::new(|text| {
        assert_eq!(text, "new question");
        None
    }));
    let _subscriber = tracing::subscriber::set_default(subscriber);
    for parts in [vec![ChatMessageContentPart::text("new question")], vec![]] {
        let request = vec![
            ChatMessage::new_user("old secret"),
            ChatMessage::new_user_with_parts(parts),
        ]
        .into();
        telemetry::chat("openai", Some("test"), &request, async {
            Ok(ChatCompletionResponse::default())
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn model_called_from_a_stream_callback_owns_its_usage() {
    let exported = InMemorySpanExporter::default();
    let sdk = SdkTracerProvider::builder()
        .with_simple_exporter(exported.clone())
        .build();
    let subscriber =
        tracing_subscriber::registry().with(OpenTelemetryLayer::new(sdk.tracer("test")));
    let _subscriber = tracing::subscriber::set_default(subscriber);
    let outer = telemetry::model_span("openai", Some("outer"), None, true);
    let mut stream = telemetry::stream(outer, async {
        Box::pin(futures_util::stream::once(async {
            telemetry::record_usage(&Usage {
                prompt_tokens: 7,
                ..Default::default()
            });
            let inner = telemetry::model_span("openai", Some("inner"), None, false);
            telemetry::request(inner, async {
                tokio::task::yield_now().await;
                telemetry::record_usage(&Usage {
                    prompt_tokens: 15,
                    ..Default::default()
                });
                Ok(())
            })
            .await?;
            Err(
                swiftide_core::chat_completion::errors::LanguageModelError::transient(
                    "callback failed",
                ),
            )
        })) as swiftide_core::ChatCompletionStream
    })
    .await;
    assert!(stream.next().await.unwrap().is_err());
    drop(stream);
    let spans = exported.get_finished_spans().unwrap();
    for (name, expected) in [("chat outer", 7), ("chat inner", 15)] {
        let span = spans.iter().find(|s| s.name == name).unwrap();
        let counts: Vec<_> = span
            .attributes
            .iter()
            .filter(|a| a.key.as_str() == "gen_ai.usage.input_tokens")
            .map(|a| &a.value)
            .collect();
        assert_eq!(counts, [&Value::I64(expected)]);
    }
}

#[test]
fn known_audio_is_split_out_of_usage_without_changing_token_totals() {
    use opentelemetry_sdk::metrics::data::{
        AggregatedMetrics, MetricData, ResourceMetrics, ScopeMetrics,
    };
    use swiftide_core::chat_completion::{
        CompletionTokensDetails, PromptTokensDetails, UsageDetails,
    };
    let metrics = InMemoryMetricExporter::default();
    let meters = SdkMeterProvider::builder()
        .with_periodic_exporter(metrics.clone())
        .build();
    let subscriber = tracing_subscriber::registry().with(GenAiMetrics::new(&meters.meter("test")));
    tracing::subscriber::with_default(subscriber, || {
        let span = telemetry::model_span("openai", Some("audio"), None, false);
        telemetry::usage(
            &span,
            &Usage {
                prompt_tokens: 12,
                completion_tokens: 5,
                total_tokens: 17,
                details: Some(UsageDetails {
                    prompt_tokens_details: Some(PromptTokensDetails {
                        audio_tokens: Some(7),
                        ..Default::default()
                    }),
                    completion_tokens_details: Some(CompletionTokensDetails {
                        audio_tokens: Some(2),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
            },
        );
    });
    meters.force_flush().unwrap();
    let data = metrics.get_finished_metrics().unwrap();
    for (name, audio, unknown) in [
        ("gen_ai.client.inference.usage.input_tokens", 7, 5),
        ("gen_ai.client.inference.usage.output_tokens", 2, 3),
    ] {
        let metric = data
            .iter()
            .flat_map(ResourceMetrics::scope_metrics)
            .flat_map(ScopeMetrics::metrics)
            .find(|m| m.name() == name)
            .unwrap();
        let AggregatedMetrics::U64(MetricData::Sum(sum)) = metric.data() else {
            panic!("expected a usage counter")
        };
        assert_eq!(sum.data_points().count(), 2);
        for (modality, expected) in [("audio", audio), ("unknown", unknown)] {
            let point = sum
                .data_points()
                .find(|p| {
                    p.attributes().any(|a| {
                        a.key.as_str() == "gen_ai.token.modality" && a.value.as_str() == modality
                    })
                })
                .unwrap();
            assert_eq!(point.value(), expected);
        }
    }
}

#[test]
fn one_mcp_tool_execution_contributes_once_to_both_durations() {
    use opentelemetry_sdk::metrics::data::{
        AggregatedMetrics, MetricData, ResourceMetrics, ScopeMetrics,
    };
    let metrics = InMemoryMetricExporter::default();
    let meters = SdkMeterProvider::builder()
        .with_periodic_exporter(metrics.clone())
        .build();
    let subscriber = tracing_subscriber::registry().with(GenAiMetrics::new(&meters.meter("test")));
    tracing::subscriber::with_default(subscriber, || {
        let span = tracing::info_span!(target:"swiftide::gen_ai","tool",
            gen_ai.operation.name="execute_tool",gen_ai.agent.name="billing",
            gen_ai.tool.name="invoice",gen_ai.tool.call.id="private-id",mcp.method.name=tracing::field::Empty);
        span.record("mcp.method.name", "tools/call");
    });
    meters.force_flush().unwrap();
    let data = metrics.get_finished_metrics().unwrap();
    for (name, dimension) in [
        ("gen_ai.execute_tool.duration", "gen_ai.agent.name"),
        ("mcp.client.operation.duration", "mcp.method.name"),
    ] {
        let metric = data
            .iter()
            .flat_map(ResourceMetrics::scope_metrics)
            .flat_map(ScopeMetrics::metrics)
            .find(|m| m.name() == name)
            .unwrap();
        let AggregatedMetrics::F64(MetricData::Histogram(histogram)) = metric.data() else {
            panic!("expected duration histogram")
        };
        let point = histogram.data_points().next().unwrap();
        assert_eq!(point.count(), 1);
        assert!(point.attributes().any(|a| a.key.as_str() == dimension));
        assert!(
            point
                .attributes()
                .all(|a| a.key.as_str() != "gen_ai.tool.call.id")
        );
    }
}

#[test]
fn mcp_duration_follows_the_mcp_convention() {
    use opentelemetry_sdk::metrics::data::{
        AggregatedMetrics, MetricData, ResourceMetrics, ScopeMetrics,
    };
    let metrics = InMemoryMetricExporter::default();
    let meters = SdkMeterProvider::builder()
        .with_periodic_exporter(metrics.clone())
        .build();
    let subscriber = tracing_subscriber::registry().with(GenAiMetrics::new(&meters.meter("test")));
    tracing::subscriber::with_default(subscriber, || {
        drop(
            tracing::info_span!(target: "swiftide::gen_ai", "tool", gen_ai.operation.name = "execute_tool",
            gen_ai.agent.name = "billing", gen_ai.tool.name = "invoice", mcp.method.name = "tools/call"),
        );
        drop(
            tracing::info_span!(target: "swiftide::gen_ai", "mcp", mcp.method.name = "tools/list"),
        );
    });
    meters.force_flush().unwrap();
    let data = metrics.get_finished_metrics().unwrap();
    let metric = data
        .iter()
        .flat_map(ResourceMetrics::scope_metrics)
        .flat_map(ScopeMetrics::metrics)
        .find(|m| m.name() == "mcp.client.operation.duration")
        .unwrap();
    let AggregatedMetrics::F64(MetricData::Histogram(histogram)) = metric.data() else {
        panic!("expected duration histogram")
    };
    assert_eq!(histogram.data_points().count(), 2);
    for point in histogram.data_points() {
        let value = |key: &str| {
            point
                .attributes()
                .find(|a| a.key.as_str() == key)
                .map(|a| a.value.to_string())
        };
        let operation =
            (value("mcp.method.name").as_deref() == Some("tools/call")).then_some("execute_tool");
        assert_eq!(value("gen_ai.operation.name").as_deref(), operation);
        assert_eq!(value("gen_ai.agent.name"), None);
        assert_eq!(
            point.bounds().collect::<Vec<_>>(),
            [
                0.01, 0.02, 0.05, 0.1, 0.2, 0.5, 1., 2., 5., 10., 30., 60., 120., 300.
            ]
        );
    }
}

#[test]
fn log_records_respect_explicit_contextual_and_absent_parents() {
    use opentelemetry::trace::TraceContextExt as _;
    use tracing_opentelemetry::OpenTelemetrySpanExt as _;
    let exported = InMemoryLogExporter::default();
    let logs = SdkLoggerProvider::builder()
        .with_simple_exporter(exported.clone())
        .build();
    let traces = SdkTracerProvider::builder().build();
    let subscriber = tracing_subscriber::registry()
        .with(OpenTelemetryLayer::new(traces.tracer("test")).with_context_activation(false))
        .with(GenAiEvents::optional(Some(logs.logger("test"))));
    let _subscriber = tracing::subscriber::set_default(subscriber);
    let parent = tracing::info_span!("explicit");
    let current = tracing::info_span!("current");
    let _entered = current.enter();
    tracing::info!(target:"swiftide::events",parent:&parent,"explicit");
    tracing::info!(target:"swiftide::events","contextual");
    tracing::info!(target:"swiftide::events",parent:None,"root");
    let records = exported.get_emitted_logs().unwrap();
    assert_eq!(records.len(), 3);
    for (record, expected) in records.iter().zip([parent.context(), current.context()]) {
        let context = record.record.trace_context().unwrap();
        assert_eq!(context.span_id, expected.span().span_context().span_id());
        assert_eq!(context.trace_id, expected.span().span_context().trace_id());
    }
    assert!(records[2].record.trace_context().is_none());
}

#[tokio::test]
async fn separate_finish_chunks_preserve_choice_order() {
    let exported = InMemorySpanExporter::default();
    let traces = SdkTracerProvider::builder()
        .with_simple_exporter(exported.clone())
        .build();
    let subscriber =
        tracing_subscriber::registry().with(OpenTelemetryLayer::new(traces.tracer("test")));
    let _subscriber = tracing::subscriber::set_default(subscriber);
    let span = telemetry::model_span("openai", Some("test"), None, true);
    let mut stream = telemetry::stream(span, async {
        let chunks =
            futures_util::stream::iter([(1, "length"), (0, "stop")]).map(|(index, reason)| {
                telemetry::record_finish_reason(index, reason);
                Ok(ChatCompletionResponse::default())
            });
        Box::pin(chunks) as swiftide_core::ChatCompletionStream
    })
    .await;
    while stream.next().await.is_some() {}
    let spans = exported.get_finished_spans().unwrap();
    let reasons = spans[0]
        .attributes
        .iter()
        .find(|kv| kv.key.as_str() == "gen_ai.response.finish_reasons")
        .unwrap();
    assert_eq!(
        reasons.value,
        Value::Array(opentelemetry::Array::String(vec![
            "stop".into(),
            "length".into()
        ]))
    );
}
