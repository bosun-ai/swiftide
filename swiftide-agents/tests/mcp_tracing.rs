//! Isolate tracing callsite interest from tests that execute without a subscriber.
#![cfg(all(feature = "otel", feature = "mcp"))]

#[path = "support/mcp_server.rs"]
mod mcp_server;
use mcp_server::{call, server};
use serde_json::json;
use swiftide_agents::mcp::McpClient;
use swiftide_core::ToolBox;

#[tokio::test]
async fn only_the_adapter_reuses_the_executing_tool_span() {
    use std::sync::{Arc, Mutex};
    use tracing::Instrument as _;
    use tracing_subscriber::{Layer, Registry, layer::Context, prelude::*};

    #[derive(Default, Clone)]
    struct Calls(Arc<Mutex<Vec<&'static str>>>);
    impl Layer<Registry> for Calls {
        fn on_new_span(
            &self,
            attrs: &tracing::span::Attributes<'_>,
            _: &tracing::Id,
            _: Context<'_, Registry>,
        ) {
            if attrs.metadata().target() == "swiftide::gen_ai" {
                self.0.lock().unwrap().push(attrs.metadata().name());
            }
        }
        fn on_record(
            &self,
            _: &tracing::Id,
            values: &tracing::span::Record<'_>,
            _: Context<'_, Registry>,
        ) {
            values.record(
                &mut |field: &tracing::field::Field, _: &dyn std::fmt::Debug| {
                    if matches!(
                        field.name(),
                        "mcp.method.name" | "error.type" | "otel.status_code"
                    ) {
                        self.0.lock().unwrap().push(field.name());
                    }
                },
            );
        }
    }
    let unsupported = McpClient::connect(server(json!({}), false)).await.unwrap();
    let client = McpClient::connect(server(json!({"tools":{}}), false))
        .await
        .unwrap();
    let tools = client.available_tools().await.unwrap();
    let calls = Calls::default();
    tracing::subscriber::set_global_default(Registry::default().with(calls.clone())).unwrap();
    let span =
        tracing::info_span!(target:"swiftide::gen_ai","tool",mcp.method.name=tracing::field::Empty);
    async {
        tools[0]
            .invoke(&(), &call(&json!({"text":null})))
            .await
            .unwrap();
        client
            .call_tool(
                "echo",
                Some(serde_json::from_value(json!({"text":"test"})).unwrap()),
            )
            .await
            .unwrap();
    }
    .instrument(span)
    .await;
    assert!(unsupported.call_tool("echo", None).await.is_err());
    assert_eq!(
        *calls.0.lock().unwrap(),
        [
            "tool",
            "mcp.method.name",
            "mcp",
            "mcp",
            "error.type",
            "otel.status_code"
        ]
    );
}
