//! Callsite interest is cached across subscribers, so test the disabled path
//! in a process with no other subscribers.
use opentelemetry::logs::LoggerProvider as _;
use opentelemetry_sdk::logs::{InMemoryLogExporter, SdkLoggerProvider};
use swiftide_otel::{GenAiEvents, telemetry};
use tracing_subscriber::prelude::*;

#[test]
fn optional_logger_obeys_local_filters_and_exports_only_when_configured() {
    let exported = InMemoryLogExporter::default();
    let logs = SdkLoggerProvider::builder()
        .with_simple_exporter(exported.clone())
        .build();
    for enabled in [false, true] {
        let app = tracing_subscriber::fmt::layer()
            .with_writer(std::io::sink)
            .with_filter(tracing_subscriber::filter::filter_fn(|m| {
                m.target() == "app"
            }));
        let subscriber = tracing_subscriber::registry()
            .with(app)
            .with(GenAiEvents::optional(enabled.then(|| logs.logger("test"))));
        tracing::subscriber::with_default(subscriber, || {
            assert!(!tracing::info_span!(target:"app","app").is_disabled());
            let model = telemetry::model_span("openai", Some("test"), None, true);
            assert_eq!(model.is_disabled(), !enabled);
            tracing::info!(target:"swiftide::events", "test event");
        });
        assert_eq!(
            exported.get_emitted_logs().unwrap().len(),
            usize::from(enabled)
        );
    }
}
