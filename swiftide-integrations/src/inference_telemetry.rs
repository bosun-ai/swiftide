//! Read only metadata from the final wire request, including provider overrides.
use serde_json::Value;

pub(crate) fn record_request(body: &Value) {
    let span = tracing::Span::current();
    if span
        .metadata()
        .is_none_or(|m| m.target() != "swiftide::gen_ai" || m.name() != "chat")
    {
        return;
    }
    let format = body["response_format"]["type"]
        .as_str()
        .or_else(|| body["text"]["format"]["type"].as_str());
    let output = match format {
        Some("json_schema" | "json_object") => Some("json"),
        Some("text") => Some("text"),
        _ => None,
    };
    let max_tokens = ["max_completion_tokens", "max_output_tokens", "max_tokens"]
        .into_iter()
        .find_map(|key| body[key].as_i64());
    span.record("gen_ai.output.type", output)
        .record(
            "gen_ai.request.choice.count",
            body["n"].as_i64().filter(|n| *n != 1),
        )
        .record(
            "gen_ai.request.seed",
            body["seed"]
                .as_i64()
                .or_else(|| body["random_seed"].as_i64()),
        )
        .record("gen_ai.request.top_k", body["top_k"].as_i64())
        .record("gen_ai.request.top_p", body["top_p"].as_f64())
        .record("gen_ai.request.temperature", body["temperature"].as_f64())
        .record("gen_ai.request.max_tokens", max_tokens)
        .record(
            "gen_ai.request.reasoning.level",
            body["reasoning_effort"]
                .as_str()
                .or_else(|| body["reasoning"]["effort"].as_str()),
        )
        .record(
            "gen_ai.request.previous_response.id",
            body["previous_response_id"].as_str(),
        )
        .record(
            "gen_ai.conversation.id",
            body["conversation"]
                .as_str()
                .or_else(|| body["conversation"]["id"].as_str()),
        )
        .record(
            "openai.request.service_tier",
            body["service_tier"].as_str().filter(|tier| *tier != "auto"),
        );
}

#[cfg(all(test, feature = "openai"))]
#[test]
fn records_the_final_request_options_without_recording_the_schema_or_messages() {
    use serde_json::json;
    use std::sync::{Arc, Mutex};
    use tracing_subscriber::{Layer, Registry, prelude::*};

    #[derive(Clone, Default)]
    struct Fields(Arc<Mutex<Vec<String>>>);
    impl Layer<Registry> for Fields {
        fn on_record(
            &self,
            _: &tracing::Id,
            values: &tracing::span::Record<'_>,
            _: tracing_subscriber::layer::Context<'_, Registry>,
        ) {
            values.record(
                &mut |field: &tracing::field::Field, value: &dyn std::fmt::Debug| {
                    self.0
                        .lock()
                        .unwrap()
                        .push(format!("{}={value:?}", field.name()));
                },
            );
        }
    }

    let fields = Fields::default();
    tracing::subscriber::with_default(Registry::default().with(fields.clone()), || {
        let _span =
            swiftide_otel::telemetry::model_span("openai", Some("test"), None, false).entered();
        let body = json!({"seed":12,"n":1,"messages":[{"content":"private"}],"response_format":{"type":"json_schema","schema":"private"}});
        let overrides = json!({"seed":42,"n":2,"top_k":5,"service_tier":"priority"});
        crate::openai::request_body_with_extra_body(&body, overrides.as_object().unwrap()).unwrap();
    });
    let recorded = fields.0.lock().unwrap();
    assert_eq!(
        *recorded,
        [
            "gen_ai.output.type=\"json\"",
            "gen_ai.request.choice.count=2",
            "gen_ai.request.seed=42",
            "gen_ai.request.top_k=5",
            "openai.request.service_tier=\"priority\"",
        ]
    );
}
