//! Measure subscriber overhead with no network or disk in the timed section.
use opentelemetry::{metrics::MeterProvider as _, trace::TracerProvider as _};
use opentelemetry_sdk::{
    metrics::SdkMeterProvider,
    trace::{Sampler, SdkTracerProvider},
};
use std::{hint::black_box, time::Instant};
use swiftide_core::chat_completion::Usage;
use swiftide_otel::telemetry;
use swiftide_otel::{GenAiMetrics, OpenTelemetryLayer};
use tracing_subscriber::prelude::*;

fn measure(label: &str) {
    let usage = Usage {
        prompt_tokens: 200,
        completion_tokens: 50,
        total_tokens: 250,
        details: None,
    };
    let mut samples = [0; 21];
    for sample in &mut samples {
        let start = Instant::now();
        for _ in 0..10_000 {
            let span = telemetry::model_span("openai", Some(black_box("model")), None, false);
            if !span.is_disabled() {
                telemetry::usage(&span, black_box(&usage));
            }
            black_box(span);
        }
        *sample = start.elapsed().as_nanos() / 10_000;
    }
    samples.sort_unstable();
    println!(
        "{label}: {} ns per operation (median of 21 batches)",
        samples[10]
    );
}

fn main() {
    measure("disabled");
    tracing::subscriber::with_default(tracing_subscriber::registry(), || measure("registry"));
    for (name, sampler) in [
        ("unsampled", Sampler::AlwaysOff),
        ("sampled", Sampler::AlwaysOn),
    ] {
        let traces = SdkTracerProvider::builder().with_sampler(sampler).build();
        let meters = SdkMeterProvider::builder()
            .with_periodic_exporter(opentelemetry_sdk::metrics::InMemoryMetricExporter::default())
            .build();
        let subscriber = tracing_subscriber::registry()
            .with(OpenTelemetryLayer::new(traces.tracer("bench")))
            .with(GenAiMetrics::new(&meters.meter("bench")));
        tracing::subscriber::with_default(subscriber, || measure(name));
    }
}
