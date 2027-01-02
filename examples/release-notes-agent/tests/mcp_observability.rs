//! Exercise the real subscriber against the independent MCP interoperability server.
#[path = "../../otel_setup.rs"]
mod telemetry;

use anyhow::Result;
use std::env;
use swiftide::{
    agents::{
        Agent,
        mcp::{McpClient, rmcp::transport::TokioChildProcess},
    },
    chat_completion::ChatMessage,
    integrations::openai::OpenAI,
};
use tokio::process::Command;

#[tokio::test]
#[ignore = "requires an OpenAI-compatible endpoint, OTLP and MCP_TEST_DIR"]
async fn invoice_tools_and_resources() -> Result<()> {
    let telemetry = telemetry::Telemetry::init(true)?;
    let mut command = Command::new("node");
    command
        .current_dir(env::var("MCP_TEST_DIR")?)
        .env_remove("OPENAI_API_KEY")
        .args([
            "--input-type=module",
            "-e",
            include_str!("../../../swiftide-agents/src/mcp/server.mjs"),
            "stdio",
        ]);
    let client = McpClient::connect(TokioChildProcess::new(command)?).await?;
    let llm = OpenAI::builder()
        .api_base(&env::var("OPENAI_BASE_URL")?)
        .api_key(&env::var("OPENAI_API_KEY")?)
        .default_prompt_model(env::var("OPENAI_MODEL")?)
        .build()?;
    let mut agent = Agent::builder()
        .name("InvoiceAgent")
        .llm(&llm)
        .add_toolbox(client.allow(["invoice.total"]).with_resource_tools())
        .limit(6)
        .build()?;
    let result = agent.query(
        "Use the invoice tool for 13 units at 9 each. List resources and read the payment terms. Then stop.",
    ).await;
    let flush = telemetry.flush().await;
    if let Err(error) = result {
        if let Err(flush_error) = flush {
            return Err(anyhow::Error::from(error)
                .context(format!("Telemetry flush also failed: {flush_error:#}")));
        }
        return Err(error.into());
    }
    flush?;
    let messages = agent.history().await?;
    for expected in ["117", "Net 30"] {
        assert!(messages.iter().any(|message| matches!(
            message,
            ChatMessage::ToolOutput(_, output)
                if output.content().is_some_and(|text| text.contains(expected))
        )));
    }
    Ok(())
}
