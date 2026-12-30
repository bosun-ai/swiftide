//! Let an agent use one tool from the Everything MCP server over stdio.
//!
//! Install Node.js 24+ with npm and set `OPENAI_API_KEY`. Running the example sends
//! a request to OpenAI and incurs model usage costs.
//! `cargo run -p swiftide-examples --example agents-mcp`
use anyhow::Result;
use swiftide::agents::mcp::rmcp::transport::{ConfigureCommandExt as _, TokioChildProcess};
use swiftide::agents::{self, mcp::McpClient};

#[tokio::main]
async fn main() -> Result<()> {
    // ANCHOR: setup
    let openai = swiftide::integrations::openai::OpenAI::builder()
        .default_prompt_model("gpt-4o-mini")
        .build()?;
    // ANCHOR_END: setup

    // ANCHOR: channel
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();

    tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            println!("{msg}");
        }
    });
    // ANCHOR_END: channel

    // ANCHOR: tools
    let transport = TokioChildProcess::new(tokio::process::Command::new("npx").configure(|cmd| {
        cmd.env_remove("OPENAI_API_KEY")
            .args(["-y", "@modelcontextprotocol/server-everything@2.5.1"]);
    }))?;
    // Filters use the original tool name. The model sees demo_get-sum.
    let client = McpClient::connect(transport)
        .await?
        .with_name("demo")
        .allow(["get-sum"]);
    // ANCHOR_END: tools

    // ANCHOR: agent
    agents::Agent::builder()
        .llm(&openai)
        .add_toolbox(client)
        // Every message added by the agent will be printed to stdout
        .on_new_message(move |_, msg| {
            let msg = msg.to_string();
            let tx = tx.clone();
            Box::pin(async move {
                tx.send(msg).unwrap();
                Ok(())
            })
        })
        .build()?
        .query("Use demo_get-sum to add 1 and 2")
        .await?;
    // ANCHOR_END: agent

    Ok(())
}
