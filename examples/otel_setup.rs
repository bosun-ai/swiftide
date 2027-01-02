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

pub struct Telemetry(Option<Providers>);

#[derive(Clone)]
struct Providers {
    traces: SdkTracerProvider,
    metrics: SdkMeterProvider,
    events: SdkLoggerProvider,
}

impl Telemetry {
    pub fn init(trace: bool) -> Result<Self> {
        const DEFAULT_LOGS: &str = "warn,swiftide_query=error,async_openai=error,swiftide_integrations=off,swiftide_agents=off";
        let logs = tracing_subscriber::fmt::layer()
            .compact()
            .with_writer(std::io::stderr)
            .with_filter(
                EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(DEFAULT_LOGS)),
            );
        let subscriber = tracing_subscriber::registry().with(logs);
        if !trace {
            subscriber.try_init()?;
            return Ok(Self(None));
        }

        let resource = Resource::builder()
            .with_service_name(env!("CARGO_PKG_NAME"))
            .build();
        let providers = Providers {
            traces: SdkTracerProvider::builder()
                .with_resource(resource.clone())
                .with_batch_exporter(
                    opentelemetry_otlp::SpanExporter::builder()
                        .with_http()
                        .build()?,
                )
                .build(),
            metrics: SdkMeterProvider::builder()
                .with_resource(resource.clone())
                .with_periodic_exporter(
                    opentelemetry_otlp::MetricExporter::builder()
                        .with_http()
                        .build()?,
                )
                .build(),
            events: SdkLoggerProvider::builder()
                .with_resource(resource)
                .with_batch_exporter(
                    opentelemetry_otlp::LogExporter::builder()
                        .with_http()
                        .build()?,
                )
                .build(),
        };
        let bridge = swiftide::otel::GenAiEvents::new(providers.events.logger("swiftide"));
        let measurements = swiftide::otel::GenAiMetrics::new(&providers.metrics.meter("swiftide"));
        let traces = swiftide::otel::OpenTelemetryLayer::new(providers.traces.tracer("swiftide"))
            .with_location(false)
            .with_threads(false)
            .with_target(false)
            .with_tracked_inactivity(false)
            .with_filter(tracing_subscriber::filter::filter_fn(
                swiftide::otel::gen_ai,
            ));
        subscriber
            .with(measurements)
            .with(traces)
            .with(bridge)
            .try_init()?;
        Ok(Self(Some(providers)))
    }

    pub async fn flush(&self) -> Result<()> {
        let Some(providers) = self.0.clone() else {
            return Ok(());
        };
        tokio::task::spawn_blocking(move || {
            let traces = providers.traces.shutdown();
            let metrics = providers.metrics.shutdown();
            let events = providers.events.shutdown();
            traces?;
            metrics?;
            events?;
            Ok(())
        })
        .await?
    }
}
