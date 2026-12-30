//! This is an example of how to build a Swiftide agent with tools using the MCP protocol.
//!
//! The agent in this example prints all messages using a channel.
use anyhow::Result;
use rmcp::transport::{ConfigureCommandExt as _, TokioChildProcess};
use swiftide::agents::{self, mcp::McpClient};

#[tokio::main]
async fn main() -> Result<()> {
    println!("Hello, agents!");

    // ANCHOR: setup
    let openai = swiftide::integrations::openai::OpenAI::builder()
        .default_embed_model("text-embeddings-3-small")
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
        cmd.args(["-y", "@modelcontextprotocol/server-everything"]);
    }))?;
    let everything_toolbox = McpClient::connect(transport).await?.allow(["add"]);
    // ANCHOR_END: tools

    // ANCHOR: agent
    agents::Agent::builder()
        .llm(&openai)
        // Add the toolbox to the agent
        .add_toolbox(everything_toolbox)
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
        .query("Use the add tool to add 1 and 2")
        .await?;
    // ANCHOR_END: agent

    Ok(())
}
