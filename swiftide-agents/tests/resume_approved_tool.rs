//! Exercise cancellation across the public agent, `OpenAI` transport and a real file write.
use std::{borrow::Cow, path::PathBuf, sync::Arc, time::Duration};

use serde_json::{Value, json};
use swiftide_agents::{Agent, tools::control::ApprovalRequired};
use swiftide_core::{
    AgentContext, ToolFeedback,
    chat_completion::{ChatMessage, Tool, ToolCall, ToolOutput, ToolSpec, errors::ToolError},
};
use swiftide_integrations::openai::OpenAI;
use tokio::{io::AsyncWriteExt, sync::Notify};
use wiremock::{Mock, MockServer, ResponseTemplate, matchers};

#[derive(Clone, Debug)]
struct AppendReceipt {
    path: PathBuf,
    written: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait::async_trait]
impl Tool for AppendReceipt {
    fn name(&self) -> Cow<'_, str> {
        "append_receipt".into()
    }

    fn tool_spec(&self) -> ToolSpec {
        ToolSpec::builder()
            .name("append_receipt")
            .description("Append a receipt to a temporary file and return its code. No arguments.")
            .build()
            .unwrap()
    }

    async fn invoke(&self, _: &dyn AgentContext, _: &ToolCall) -> Result<ToolOutput, ToolError> {
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .await
            .unwrap();
        file.write_all(b"receipt\n").await.unwrap();
        file.flush().await.unwrap();
        self.written.notify_one();
        self.release.notified().await;
        Ok(ToolOutput::text("R-7391"))
    }
}

async fn run_interrupted_turn(llm: &OpenAI, streaming: bool) {
    let dir = temp_dir::TempDir::new().unwrap();
    let tool = AppendReceipt {
        path: dir.path().join("receipts"),
        written: Arc::default(),
        release: Arc::default(),
    };
    let mut agent = Agent::builder()
        .llm(llm)
        .no_system_prompt()
        .without_default_stop_tool()
        .add_tool(ApprovalRequired::new(tool.clone()))
        .streaming(streaming)
        .limit(2)
        .build()
        .unwrap();

    agent
        .query("Call append_receipt exactly once. Then reply with only the returned receipt code.")
        .await
        .unwrap();
    let (call, _) = agent.stop_reason().unwrap().as_feedback_required().unwrap();
    assert_eq!(call.name(), "append_receipt");
    let call = call.clone();
    agent.run().await.unwrap();
    assert!(!tool.path.exists());
    agent
        .context()
        .feedback_received(&call, &ToolFeedback::approved())
        .await
        .unwrap();

    // Drop run() after the side effect, before the tool can return its result.
    tokio::select! {
        result = agent.run() => panic!("Tool should still be waiting: {result:?}"),
        () = tool.written.notified() => {}
    }
    assert_eq!(agent.history().await.unwrap().len(), 2);
    tool.release.notify_one();
    agent.run().await.unwrap();

    assert_eq!(
        tokio::fs::read_to_string(&tool.path).await.unwrap(),
        "receipt\n"
    );
    let history = agent.history().await.unwrap();
    assert!(
        matches!(history.as_slice(), [
        ChatMessage::User(_), ChatMessage::Assistant(_, _),
        ChatMessage::ToolOutput(recorded, ToolOutput::Text(output)),
        ChatMessage::Assistant(Some(answer), _)
    ] if recorded == &call && output == "R-7391" && answer.trim() == output),
        "{history:?}"
    );
}

#[tokio::test]
async fn cancelled_approved_tool_returns_one_receipt_through_openai() {
    for streaming in [false, true] {
        let server = MockServer::start().await;
        for (index, message) in [
            json!({"role":"assistant","tool_calls":[{
                "id":"call_receipt", "type":"function",
                "function":{"name":"append_receipt","arguments":"{}"}
            }]}),
            json!({"role":"assistant","content":"R-7391"}),
        ]
        .into_iter()
        .enumerate()
        {
            let mut choice =
                json!({"index":0,"finish_reason":if index == 0 {"tool_calls"} else {"stop"}});
            choice[if streaming { "delta" } else { "message" }] = message;
            if streaming && index == 0 {
                choice["delta"]["tool_calls"][0]["index"] = json!(0);
            }
            let response = json!({"id":format!("chatcmpl-{index}"),"created":1,"model":"test-model",
                "object":if streaming {"chat.completion.chunk"} else {"chat.completion"},"choices":[choice]});
            let template = if streaming {
                // A valid SSE stream may start with a UTF-8 byte order mark.
                ResponseTemplate::new(200).set_body_raw(
                    format!("\u{feff}data: {response}\n\ndata: [DONE]\n\n"),
                    "text/event-stream",
                )
            } else {
                ResponseTemplate::new(200).set_body_json(response)
            };
            Mock::given(matchers::method("POST"))
                .and(matchers::path("/chat/completions"))
                .respond_with(template)
                .up_to_n_times(1)
                .expect(1)
                .mount(&server)
                .await;
        }
        let llm = OpenAI::builder()
            .api_base(server.uri())
            .api_key("test-key")
            .default_prompt_model("test-model")
            .use_responses_api(false)
            .build()
            .unwrap();
        tokio::time::timeout(
            Duration::from_secs(10),
            run_interrupted_turn(&llm, streaming),
        )
        .await
        .unwrap();
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2);
        let body: Value = serde_json::from_slice(&requests[1].body).unwrap();
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[1]["tool_calls"][0]["id"], "call_receipt");
        assert_eq!(messages[2]["role"], "tool");
        assert_eq!(messages[2]["tool_call_id"], "call_receipt");
        assert_eq!(messages[2]["content"], "R-7391");
    }
}

#[tokio::test]
#[ignore = "Requires OPENAI_BASE_URL, OPENAI_API_KEY and OPENAI_MODEL for Bifrost"]
async fn cancelled_approved_tool_returns_one_receipt_through_bifrost() {
    let llm = OpenAI::builder()
        .api_base(std::env::var("OPENAI_BASE_URL").unwrap())
        .api_key(std::env::var("OPENAI_API_KEY").unwrap())
        .default_prompt_model(std::env::var("OPENAI_MODEL").unwrap())
        .use_responses_api(false)
        .build()
        .unwrap();
    tokio::time::timeout(Duration::from_mins(1), run_interrupted_turn(&llm, false))
        .await
        .unwrap();
}
