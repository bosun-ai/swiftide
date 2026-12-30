//! Optional GitHub tools from the GitHub MCP server.
use std::{env, process::Stdio, time::Duration};

use anyhow::{Context as _, Result, bail};

use swiftide::agents::mcp::rmcp::transport::{ConfigureCommandExt as _, TokioChildProcess};
use swiftide::{agents::mcp::McpClient, traits::ToolBox};
use tokio::{process::Command, time::timeout};

/// Read-only tools the agent may use to look up the pull requests behind commits.
const GITHUB_TOOLS: [&str; 2] = ["get_pull_request", "get_issue"];

// ANCHOR: mcp
/// Starts `@modelcontextprotocol/server-github` with `npx` and exposes a few of its tools.
///
/// Errors explain what is missing, so the caller can carry on without GitHub.
pub async fn github_toolbox() -> Result<impl ToolBox> {
    let token = env::var("GITHUB_PERSONAL_ACCESS_TOKEN")
        .or_else(|_| env::var("GITHUB_TOKEN"))
        .context("set GITHUB_PERSONAL_ACCESS_TOKEN (or GITHUB_TOKEN)")?;

    let server = Command::new("npx").configure(|cmd| {
        cmd.args(["-y", "@modelcontextprotocol/server-github"])
            .env("GITHUB_PERSONAL_ACCESS_TOKEN", token);
    });
    let (transport, _stderr) = TokioChildProcess::builder(server)
        .stderr(Stdio::null())
        .spawn()
        .context("could not run `npx`; is Node.js installed?")?;

    let toolbox = timeout(Duration::from_mins(1), McpClient::connect(transport))
        .await
        .context("the GitHub MCP server did not start within a minute")?
        .context("the GitHub MCP server failed to start")?;
    let toolbox = toolbox.allow(GITHUB_TOOLS);

    // Fail early, rather than mid-run, if the server does not offer the tools we expect.
    let available = toolbox.available_tools().await?;
    if available.len() != GITHUB_TOOLS.len() {
        bail!("the GitHub MCP server does not offer {GITHUB_TOOLS:?}");
    }
    Ok(toolbox)
}
// ANCHOR_END: mcp
