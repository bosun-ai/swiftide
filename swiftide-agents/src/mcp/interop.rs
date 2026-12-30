//! Run against the TypeScript SDK without adding Node to the normal test suite.
//! ```sh
//! export MCP_TEST_DIR=$(mktemp -d)
//! npm install --prefix "$MCP_TEST_DIR" --ignore-scripts @modelcontextprotocol/server@2.3.1 @modelcontextprotocol/node@2.1.1 zod@4.6.7
//! cargo test -p swiftide-agents --features mcp --lib mcp::interop -- --ignored --nocapture --test-threads=1
//! ```
//! To use a live model instead of the scripted endpoint set `BIFROST_MODEL`,
//! `BIFROST_URL` (including /v1) and `BIFROST_API_KEY` for the same command.
//! This sends synthetic invoices to the selected model and incurs inference costs.
use super::McpClient;
use crate::Agent;
use rmcp::{
    model::{ContentBlock, ProtocolVersion, ResourceContents},
    transport::{StreamableHttpClientTransport, TokioChildProcess},
};
use serde_json::{Value, json};
use std::{process::Stdio, time::Duration};
use swiftide_integrations::openai::{OpenAI, OpenAIConfig};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
    time::timeout,
};
use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::method};

fn node(mode: &str) -> Command {
    let mut command = Command::new("node");
    command
        .current_dir(
            std::env::var_os("MCP_TEST_DIR")
                .expect("Set MCP_TEST_DIR to the npm installation directory"),
        )
        .args([
            "--input-type=module",
            "-e",
            include_str!("server.mjs"),
            mode,
        ])
        .env_remove("BIFROST_API_KEY")
        .kill_on_drop(true);
    command
}

#[tokio::test]
#[ignore = "requires the TypeScript MCP SDK"]
async fn modern_stdio() {
    stdio("stdio", ProtocolVersion::V_2026_07_28).await;
}

#[tokio::test]
#[ignore = "requires the TypeScript MCP SDK"]
async fn legacy_stdio() {
    stdio("legacy", ProtocolVersion::V_2025_11_25).await;
}

async fn stdio(mode: &str, version: ProtocolVersion) {
    let transport = TokioChildProcess::new(node(mode)).unwrap();
    let client = timeout(Duration::from_secs(15), McpClient::connect(transport))
        .await
        .unwrap()
        .unwrap();
    verify(client, version).await;
}

#[tokio::test]
#[ignore = "requires the TypeScript MCP SDK"]
async fn modern_http() {
    let mut child = node("http").stdout(Stdio::piped()).spawn().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let url = timeout(Duration::from_secs(10), lines.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(url.starts_with("http://127.0.0.1:"));
    let transport = StreamableHttpClientTransport::from_uri(url);
    let client = timeout(Duration::from_secs(15), McpClient::connect(transport))
        .await
        .unwrap()
        .unwrap();
    verify(client, ProtocolVersion::V_2026_07_28).await;
    child.kill().await.unwrap();
}

async fn verify(client: McpClient, version: ProtocolVersion) {
    let client = client.with_timeout(Duration::from_secs(5));
    let info = client.service().peer_info().unwrap();
    assert_eq!(info.protocol_version, version);
    println!("Negotiated {:?}", info.protocol_version);
    let tools = client.list_tools().await.unwrap();
    assert_eq!(tools.len(), 2);
    assert!(
        tools
            .iter()
            .any(|t| t.name == "invoice.total" && t.output_schema.is_some())
    );
    let resources = client.list_resources().await.unwrap();
    assert_eq!(resources[0].uri, "ledger://terms");
    assert_eq!(
        client.list_resource_templates().await.unwrap()[0].uri_template,
        "ledger://invoice/{id}"
    );
    let invoice = client.read_resource("ledger://invoice/17").await.unwrap();
    assert!(
        matches!(&invoice.contents[0],ResourceContents::TextResourceContents{text,..} if text=="Invoice 17")
    );
    assert_eq!(client.list_prompts().await.unwrap()[0].name, "review");
    let prompt = client
        .get_prompt(
            "review",
            Some(serde_json::from_value(json!({"id":"17"})).unwrap()),
        )
        .await
        .unwrap();
    assert!(
        matches!(&prompt.messages[0].content,ContentBlock::Text(t) if t.text=="Review invoice 17")
    );
    println!(
        "Resource {:?}, prompt {:?}",
        invoice.contents, prompt.messages
    );
    let bad = client
        .call_tool(
            "invoice.total",
            Some(serde_json::from_value(json!({"units":"invalid"})).unwrap()),
        )
        .await
        .unwrap();
    assert_eq!(bad.is_error, Some(true));
    println!("Invalid arguments rejected: {:?}", bad.content);
    let client = client.allow(["invoice.total"]).with_resource_tools();
    if let Ok(model) = std::env::var("BIFROST_MODEL") {
        live_agent(client, &model).await;
        return;
    }
    agent_turn(client.clone(), 7, 6, 42).await;
    agent_turn(client, 13, 9, 117).await;
}

// Only the model is scripted. Inspect both HTTP requests sent by Swiftide's OpenAI adapter.
async fn agent_turn(client: McpClient, units: u32, price: u32, expected: u32) {
    let model = MockServer::start().await;
    let arguments = json!({"units":units,"price":price}).to_string();
    let calls = json!([
        {"type":"function", "id":"calc", "function":{
            "name":"ledger_invoice_total", "arguments":arguments
        }},
        {"type":"function", "id":"terms", "function":{
            "name":"ledger_read_resource", "arguments":r#"{"uri":"ledger://terms"}"#
        }}
    ]);
    Mock::given(method("POST"))
        .respond_with(move |request: &Request| {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            let done = body["messages"].as_array().unwrap().iter().any(|msg| msg["role"] == "tool");
            let message = if done {
                json!({"role":"assistant","content":"Done"})
            } else {
                json!({"role":"assistant","tool_calls":calls})
            };
            ResponseTemplate::new(200).set_body_json(json!({
                "id":"completion","object":"chat.completion","created":1,"model":"test",
                "choices":[{"index":0,"message":message,"finish_reason":if done{"stop"}else{"tool_calls"}}]
            }))
        })
        .mount(&model).await;
    let config = OpenAIConfig::new()
        .with_api_base(model.uri())
        .with_api_key("local-test");
    let llm = OpenAI::builder()
        .client(async_openai::Client::with_config(config))
        .default_prompt_model("test")
        .build()
        .unwrap();
    let mut agent = Agent::builder()
        .llm(&llm)
        .add_toolbox(client)
        .limit(3)
        .build()
        .unwrap();
    timeout(
        Duration::from_secs(15),
        agent.query(format!(
            "Calculate {units} units at {price} and read payment terms."
        )),
    )
    .await
    .unwrap()
    .unwrap();
    let requests = model.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    let first: Value = serde_json::from_slice(&requests[0].body).unwrap();
    let names: Vec<_> = first["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["function"]["name"].as_str().unwrap())
        .collect();
    println!("Input {units} x {price}, tools offered: {names:?}");
    assert!(names.contains(&"ledger_invoice_total") && names.contains(&"ledger_read_resource"));
    assert!(!names.contains(&"ledger_hidden"));
    let second: Value = serde_json::from_slice(&requests[1].body).unwrap();
    let results: Vec<_> = second["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "tool")
        .collect();
    println!("Tool results sent to model: {}", json!(results));
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["tool_call_id"], "calc");
    assert_eq!(
        results[0]["content"],
        format!("Invoice calculated\n{}", json!({"total":expected}))
    );
    assert_eq!(results[1]["tool_call_id"], "terms");
    assert_eq!(results[1]["content"], "ledger://terms\nNet 30");
}

async fn live_agent(client: McpClient, model: &str) {
    use swiftide_core::chat_completion::ChatMessage;
    let config = OpenAIConfig::new()
        .with_api_base(std::env::var("BIFROST_URL").unwrap())
        .with_api_key("bifrost")
        .with_header("x-bf-vk", std::env::var("BIFROST_API_KEY").unwrap())
        .unwrap();
    let llm = OpenAI::builder()
        .client(async_openai::Client::with_config(config))
        .default_prompt_model(model)
        .build()
        .unwrap();
    let mut agent = Agent::builder()
        .llm(&llm)
        .system_prompt(
            "Use the requested tools. Give your answer in an assistant message before stopping.",
        )
        .add_toolbox(client)
        .limit(5)
        .build()
        .unwrap();
    let query = "Use the invoice tool to calculate 13 units at 9 each. Discover the payment terms URI using the resource list tool, then read that resource. Report only the numeric total and the payment terms in plain text.";
    println!("Bifrost model {model}, query {query}");
    timeout(Duration::from_secs(90), agent.query(query))
        .await
        .unwrap()
        .unwrap();
    let history = agent.history().await.unwrap();
    let mut outputs = std::collections::HashMap::new();
    for message in &history {
        if let ChatMessage::ToolOutput(call, result) = message {
            println!(
                "{} {} {:?} -> {:?}",
                call.id(),
                call.name(),
                call.args(),
                result
            );
            assert!(!result.is_fail());
            if let Some(content) = result.content() {
                outputs.insert(call.name(), content);
            }
        }
    }
    assert!(outputs["ledger_invoice_total"].contains("117"));
    assert!(outputs["ledger_list_resources"].contains("ledger://terms"));
    assert!(outputs["ledger_read_resource"].contains("Net 30"));
    let Some(ChatMessage::Assistant(Some(answer), _)) = history
        .iter()
        .rev()
        .find(|msg| matches!(msg, ChatMessage::Assistant(Some(text), _) if !text.is_empty()))
    else {
        panic!("Missing final answer")
    };
    println!("Final answer: {answer}");
    assert!(answer.contains("117") && answer.to_lowercase().contains("net 30"));
}
