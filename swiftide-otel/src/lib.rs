//! Subscriber support for Swiftide GenAI telemetry.
pub use tracing_opentelemetry::OpenTelemetryLayer;

/// Export Swiftide operation spans only. Combine with application targets for upstream parents.
#[must_use]
pub fn gen_ai(metadata: &tracing::Metadata<'_>) -> bool {
    metadata.is_span() && metadata.target() == "swiftide::gen_ai"
}

mod metrics;
pub use metrics::GenAiMetrics;

mod events;
pub use events::{Content,GenAiEvents,details};
