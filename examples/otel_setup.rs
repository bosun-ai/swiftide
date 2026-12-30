// Application-owned OTLP export for the standalone examples.
use anyhow::Result;
use opentelemetry::logs::LoggerProvider as _;
use opentelemetry::{metrics::MeterProvider as _, trace::TracerProvider as _};
use opentelemetry_sdk::logs::SdkLoggerProvider;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use opentelemetry_sdk::{Resource, trace::SdkTracerProvider};
use tracing_subscriber::{
    EnvFilter, Layer as _, layer::SubscriberExt as _, util::SubscriberInitExt as _,
};

pub struct Telemetry(
    Option<SdkTracerProvider>,
    Option<SdkMeterProvider>,
    Option<SdkLoggerProvider>,
);

impl Telemetry {
    pub fn init(trace: bool) -> Result<Self> {
        const DEFAULT_LOGS: &str = "warn,swiftide_query=error,async_openai=error,swiftide_integrations=off,swiftide_agents=off";
        let logs = tracing_subscriber::fmt::layer()
            .compact()
            .with_writer(std::io::stderr)
            .with_filter(
                EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(DEFAULT_LOGS)),
            );
        let provider = if trace {
            let exporter = opentelemetry_otlp::SpanExporter::builder()
                .with_http()
                .build()?;
            Some(
                SdkTracerProvider::builder()
                    .with_resource(
                        Resource::builder()
                            .with_service_name(env!("CARGO_PKG_NAME"))
                            .build(),
                    )
                    .with_batch_exporter(exporter)
                    .build(),
            )
        } else {
            None
        };
        let metrics = if trace {
            let exporter = opentelemetry_otlp::MetricExporter::builder()
                .with_http()
                .build()?;
            Some(
                SdkMeterProvider::builder()
                    .with_resource(
                        Resource::builder()
                            .with_service_name(env!("CARGO_PKG_NAME"))
                            .build(),
                    )
                    .with_periodic_exporter(exporter)
                    .build(),
            )
        } else {
            None
        };
        let events = if trace {
            let exporter = opentelemetry_otlp::LogExporter::builder()
                .with_http()
                .build()?;
            Some(
                SdkLoggerProvider::builder()
                    .with_resource(
                        Resource::builder()
                            .with_service_name(env!("CARGO_PKG_NAME"))
                            .build(),
                    )
                    .with_batch_exporter(exporter)
                    .build(),
            )
        } else {
            None
        };
        let bridge = events
            .as_ref()
            .map(|sdk| swiftide::otel::GenAiEvents::new(sdk.logger("swiftide")));
        let measurements = metrics
            .as_ref()
            .map(|sdk| swiftide::otel::GenAiMetrics::new(&sdk.meter("swiftide")));
        let traces = provider.as_ref().map(|sdk| {
            swiftide::otel::OpenTelemetryLayer::new(sdk.tracer("swiftide"))
                .with_location(false)
                .with_threads(false)
                .with_target(false)
                .with_tracked_inactivity(false)
                .with_filter(tracing_subscriber::filter::filter_fn(
                    swiftide::otel::gen_ai,
                ))
        });
        let subscriber = tracing_subscriber::registry()
            .with(logs)
            .with(measurements)
            .with(traces);
        // Option<Layer> does not forward on_register_dispatch.
        if let Some(bridge) = bridge {
            subscriber.with(bridge).try_init()?;
        } else {
            subscriber.try_init()?;
        }
        Ok(Self(provider, metrics, events))
    }

    pub async fn flush(&self) -> Result<()> {
        let (traces, metrics, events) = (self.0.clone(), self.1.clone(), self.2.clone());
        tokio::task::spawn_blocking(move || {
            let traces = traces.map(|p| p.shutdown()).transpose();
            let metrics = metrics.map(|p| p.shutdown()).transpose();
            let events = events.map(|p| p.shutdown()).transpose();
            traces?;
            metrics?;
            events?;
            Ok(())
        })
        .await?
    }
}
