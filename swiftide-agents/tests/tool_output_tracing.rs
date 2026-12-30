//! Tool outputs are traced as they end up in the history, after `AfterTool` hooks have run.
//!
//! Lives in its own test binary because tracing caches callsite interest globally; a capturing
//! subscriber in the shared lib test binary would race with other tests.
use std::sync::{Arc, Mutex};

use serde::ser::Error as _;
use swiftide_agents::test_utils::MockTool;
use swiftide_agents::{Agent, chat_request, chat_response, user};
use swiftide_core::chat_completion::errors::ToolError;
use swiftide_core::chat_completion::{ChatCompletionResponse, Tool as _, ToolCall, ToolOutput};
use swiftide_core::test_utils::MockChatCompletion;
use tracing::field::{Field, Visit};
use tracing_subscriber::layer::{Context, SubscriberExt as _};
use tracing_subscriber::registry::LookupSpan;

/// Captures the outputs recorded as tracing fields within `tool` spans
#[derive(Clone, Default)]
struct TracedToolOutputs(Arc<Mutex<Vec<String>>>);

impl TracedToolOutputs {
    fn take(&self) -> Vec<String> {
        std::mem::take(&mut self.0.lock().unwrap())
    }
}

impl<S> tracing_subscriber::Layer<S> for TracedToolOutputs
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_event(&self, event: &tracing::Event<'_>, ctx: Context<'_, S>) {
        struct OutputField(Option<String>);
        impl Visit for OutputField {
            fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                if matches!(field.name(), "output" | "langfuse.output") {
                    self.0 = Some(format!("{value:?}"));
                }
            }
        }

        if ctx
            .event_span(event)
            .is_none_or(|span| span.name() != "tool")
        {
            return;
        }
        let mut visitor = OutputField(None);
        event.record(&mut visitor);
        if let Some(output) = visitor.0 {
            self.0.lock().unwrap().push(output);
        }
    }
}

#[derive(Clone, Default)]
struct Invocations {
    closed: Arc<Mutex<Vec<&'static str>>>,
    reasons: Arc<Mutex<Vec<String>>>,
}

impl<S: tracing::Subscriber + for<'a> LookupSpan<'a>> tracing_subscriber::Layer<S> for Invocations {
    fn on_record(
        &self,
        id: &tracing::span::Id,
        values: &tracing::span::Record<'_>,
        ctx: Context<'_, S>,
    ) {
        if ctx
            .span(id)
            .is_some_and(|span| span.name() == "invoke_agent")
        {
            struct StopReason<'a>(&'a Mutex<Vec<String>>);
            impl Visit for StopReason<'_> {
                fn record_debug(&mut self, _: &Field, _: &dyn std::fmt::Debug) {}
                fn record_str(&mut self, field: &Field, value: &str) {
                    if field.name() == "swiftide.stop_reason" {
                        self.0.lock().unwrap().push(value.to_owned());
                    }
                }
            }
            values.record(&mut StopReason(&self.reasons));
        }
    }

    fn on_close(&self, id: tracing::span::Id, ctx: Context<'_, S>) {
        if let Some(span) = ctx.span(&id)
            && span.metadata().target() == "swiftide::gen_ai"
        {
            self.closed.lock().unwrap().push(span.name());
        }
    }
}

fn agent_calling(
    mock_tool: MockTool,
    after_tool: Option<fn(&mut Result<ToolOutput, ToolError>)>,
) -> Agent {
    let mock_llm = MockChatCompletion::new();
    mock_llm.expect_complete(
        chat_request! { user!("Hello"); tools = [mock_tool.clone()] },
        Ok(chat_response! { "Calling"; tool_calls = ["mock_tool"] }),
    );

    let mut builder = Agent::builder();
    builder.tools([mock_tool]).llm(&mock_llm).no_system_prompt();
    if let Some(after_tool) = after_tool {
        builder.after_tool(
            move |_: &mut Agent, _: &ToolCall, output: &mut Result<ToolOutput, ToolError>| {
                after_tool(output);
                Box::pin(async { Ok(()) })
            },
        );
    }
    builder.build().unwrap()
}

#[tokio::test]
async fn traces_tool_output_as_it_ends_up_in_history() {
    let traced = TracedToolOutputs::default();
    let invocations = Invocations::default();
    tracing::subscriber::set_global_default(
        tracing_subscriber::registry()
            .with(traced.clone())
            .with(invocations.clone()),
    )
    .unwrap();

    // An AfterTool hook truncates the output; only the truncated output is traced
    let mock_tool = MockTool::default();
    mock_tool.expect_invoke_ok("huge raw output".into(), None);
    agent_calling(mock_tool, Some(|output| *output = Ok("truncated".into())))
        .query_once("Hello")
        .await
        .unwrap();
    if cfg!(feature = "langfuse") {
        assert_eq!(traced.take(), ["truncated"]);
    } else {
        assert!(
            traced.take().is_empty(),
            "ordinary tracing must omit tool content"
        );
    }

    // A failed tool call is traced as the failure the LLM gets to see
    let mock_tool = MockTool::default();
    mock_tool.expect_invoke(
        Err(ToolError::WrongArguments(serde_json::Error::custom(
            "missing",
        ))),
        None,
    );
    agent_calling(mock_tool, None)
        .query_once("Hello")
        .await
        .unwrap();
    if cfg!(feature = "langfuse") {
        assert_eq!(
            traced.take(),
            ["Tool call failed: arguments for tool failed to parse: missing"]
        );
    } else {
        assert!(traced.take().is_empty());
    }

    let mock_llm = MockChatCompletion::new();
    mock_llm.expect_complete(
        chat_request! { user!("Hello"); tools = [] },
        Ok(chat_response! { "Calling"; tool_calls = ["unavailable"] }),
    );
    Agent::builder()
        .llm(&mock_llm)
        .build()
        .unwrap()
        .query_once("Hello")
        .await
        .unwrap();
    if cfg!(feature = "langfuse") {
        assert_eq!(
            traced.take(),
            ["Tool call failed: Unknown tool 'unavailable'. Use an available tool."]
        );
    } else {
        assert!(traced.take().is_empty());
    }

    // Keep the agent alive while approval is pending. No parent span may
    // retain the wait for human feedback as part of the tool duration.
    invocations.closed.lock().unwrap().clear();
    invocations.reasons.lock().unwrap().clear();
    let tool = MockTool::default();
    tool.expect_invoke_ok("charged".into(), None);
    let mut agent = agent_calling(
        tool,
        Some(|output| *output = Ok(ToolOutput::feedback_required(None))),
    );
    agent.query_once("Hello").await.unwrap();
    let closed = invocations.closed.lock().unwrap();
    if cfg!(feature = "otel") {
        assert_eq!(*closed, ["tool", "step", "invoke_agent"]);
        assert_eq!(*invocations.reasons.lock().unwrap(), ["feedback_required"]);
    } else {
        assert!(closed.is_empty());
    }
}
