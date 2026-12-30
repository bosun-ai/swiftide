//! Run with Node.js 24+ and npm installed. No model or API key is needed.
//! `cargo run -p swiftide-agents --features mcp --example mcp_context`
use std::time::Duration;

use anyhow::{Result, ensure};
use serde_json::json;
use swiftide_agents::mcp::McpClient;
use swiftide_agents::mcp::rmcp::{
    model::{ContentBlock, ResourceContents},
    transport::TokioChildProcess,
};
use tokio::process::Command;

#[tokio::main]
async fn main() -> Result<()> {
    let mut command = Command::new("npx");
    command
        .env_remove("OPENAI_API_KEY")
        .args(["-y", "@modelcontextprotocol/server-everything@2.5.1"]);
    let client = McpClient::connect(TokioChildProcess::new(command)?)
        .await?
        .with_timeout(Duration::from_secs(10));

    let tools = client.list_tools().await?;
    let prompts = client.list_prompts().await?;
    let resources = client.list_resources().await?;
    let templates = client.list_resource_templates().await?;
    println!(
        "Found {} tools, {} prompts, {} resources and {} templates",
        tools.len(),
        prompts.len(),
        resources.len(),
        templates.len()
    );

    // Direct calls use the original server name and preserve typed results.
    let arguments = serde_json::from_value(json!({"a": 7, "b": 6}))?;
    let result = client.call_tool("get-sum", Some(arguments)).await?;
    ensure!(result.is_error != Some(true), "Sum failed");
    for block in result.content {
        if let ContentBlock::Text(text) = block {
            println!("{}", text.text);
        }
    }

    // Expand the server's text resource template with an integer ID.
    let resource = client
        .read_resource("demo://resource/dynamic/text/17")
        .await?;
    for part in resource.contents {
        if let ResourceContents::TextResourceContents { uri, text, .. } = part {
            println!("{uri} → {text}");
        }
    }

    // The application chooses which prompt to resolve and what to do with its messages.
    let arguments = serde_json::from_value(json!({"city": "Portland", "state": "Oregon"}))?;
    let prompt = client.get_prompt("args-prompt", Some(arguments)).await?;
    for message in prompt.messages {
        if let ContentBlock::Text(text) = message.content {
            println!("{:?} → {}", message.role, text.text);
        }
    }
    client.cancel();
    Ok(())
}
