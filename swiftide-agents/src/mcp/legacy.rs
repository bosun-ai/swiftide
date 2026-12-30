//! Preserve the previous API until its removal in a breaking release.
#![allow(deprecated)]
use std::borrow::Cow;
use std::sync::Arc;

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use rmcp::RoleClient;
use rmcp::ServiceExt;
use rmcp::model::{
    CallToolRequestParams, ClientCapabilities, ClientConfig, Implementation,
    InitializeRequestParams,
};
use rmcp::service::RunningService;
use rmcp::transport::IntoTransport;
use schemars::Schema;
use serde::{Deserialize, Serialize};
use swiftide_core::CommandError;
use swiftide_core::chat_completion::ToolCall;
use swiftide_core::{
    Tool, ToolBox,
    chat_completion::{ToolSpec, errors::ToolError},
};
use tokio::sync::RwLock;

/// Original serialized toolbox filter. New clients use the consuming filter methods.
#[deprecated(note = "Use McpClient::allow or McpClient::deny")]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ToolFilter {
    Blacklist(Vec<String>),
    Whitelist(Vec<String>),
}

/// Original toolbox with mutable configuration, `server:tool` names and async shutdown.
/// Use [`crate::mcp::McpClient`] for modern discovery, prompts and resources.
#[deprecated(note = "Use agents::mcp::McpClient and McpClient::connect")]
#[derive(Clone)]
pub struct LegacyToolbox {
    service: Arc<RwLock<Option<RunningService<RoleClient, InitializeRequestParams>>>>,

    /// Optional human readable name for the toolbox
    name: Option<String>,

    filter: Arc<Option<ToolFilter>>,
}

impl LegacyToolbox {
    /// Hide these server tools from the agent.
    pub fn with_blacklist<ITEM: Into<String>, I: IntoIterator<Item = ITEM>>(
        &mut self,
        names: I,
    ) -> &mut Self {
        let list = names.into_iter().map(Into::into).collect::<Vec<_>>();
        self.filter = Some(ToolFilter::Blacklist(list)).into();
        self
    }

    /// Only expose these server tools to the agent.
    pub fn with_whitelist<ITEM: Into<String>, I: IntoIterator<Item = ITEM>>(
        &mut self,
        names: I,
    ) -> &mut Self {
        let list = names.into_iter().map(Into::into).collect::<Vec<_>>();
        self.filter = Some(ToolFilter::Whitelist(list)).into();
        self
    }

    /// Apply a custom filter to the tools
    pub fn with_filter(&mut self, filter: ToolFilter) -> &mut Self {
        self.filter = Some(filter).into();
        self
    }

    /// Set a display name for the toolbox
    ///
    /// If the server does not report a name, its tools are prefixed with this name instead.
    pub fn with_name(&mut self, name: impl Into<String>) -> &mut Self {
        self.name = Some(name.into());
        self
    }

    /// Return the configured toolbox label or the original default.
    pub fn name(&self) -> &str {
        self.name.as_deref().unwrap_or("MCP Toolbox")
    }

    /// Create a new toolbox from a transport
    ///
    /// # Errors
    ///
    /// Errors if the transport fails to connect
    pub async fn try_from_transport<
        E: std::error::Error + From<std::io::Error> + Send + Sync + 'static,
        A,
    >(
        transport: impl IntoTransport<RoleClient, E, A>,
    ) -> Result<Self> {
        let mut info = ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new("swiftide", env!("CARGO_PKG_VERSION")),
        );
        // This constructor keeps the initialization handshake used by existing servers.
        info.protocol_version = rmcp::model::ProtocolVersion::LATEST_WITH_INITIALIZE;
        Ok(Self::from_running_service(info.serve(transport).await?))
    }

    /// Create a new toolbox from a running service
    pub fn from_running_service(
        service: RunningService<RoleClient, InitializeRequestParams>,
    ) -> Self {
        Self {
            service: Arc::new(RwLock::new(Some(service))),
            filter: None.into(),
            name: None,
        }
    }

    /// Disconnects from the MCP server if it is running
    ///
    /// If it is not running, an Ok is returned and it logs a tracing message
    ///
    /// # Errors
    ///
    /// Errors if the service is running but cannot be stopped
    pub async fn cancel(&mut self) -> Result<()> {
        // Interrupt requests before waiting for the read guards held during RPCs.
        if let Some(service) = self.service.read().await.as_ref() {
            service.cancellation_token().cancel();
        }
        let mut lock = self.service.write().await;
        let Some(service) = std::mem::take(&mut *lock) else {
            tracing::warn!("mcp server is not running");
            return Ok(());
        };

        tracing::debug!(name = self.name(), "Stopping mcp server");

        service
            .cancel()
            .await
            .context("failed to stop mcp server")?;

        Ok(())
    }
}

#[async_trait]
impl ToolBox for LegacyToolbox {
    #[cfg_attr(feature = "otel", tracing::instrument(
        target = "swiftide::gen_ai",
        name = "tools/list",
        skip_all,
        fields(
            otel.kind = "client",
            mcp.method.name = "tools/list",
            error.type,
            otel.status_code
        )
    ))]
    async fn available_tools(&self) -> Result<Vec<Box<dyn Tool>>> {
        let result = async {
            let Some(service) = &*self.service.read().await else {
                anyhow::bail!("No service available");
            };
            tracing::debug!(name = self.name(), "Connecting to mcp server");
            let peer_info = service.peer_info();

            tracing::debug!(name = self.name(), "Listing tools from mcp server");
            let tools = service
                .list_all_tools()
                .await
                .context("Failed to list tools")?;

            let filter = self.filter.as_ref();
            let server_name = tool_name_prefix(
                peer_info
                    .as_ref()
                    .and_then(|info| info.server_info.as_ref())
                    .map(|server| server.name.as_str()),
                self.name.as_deref(),
            );

            let tools = tools
                .into_iter()
                .filter(|tool| match &filter {
                    Some(ToolFilter::Blacklist(blacklist)) => {
                        !blacklist.iter().any(|blocked| blocked == &tool.name)
                    }
                    Some(ToolFilter::Whitelist(whitelist)) => {
                        whitelist.iter().any(|allowed| allowed == &tool.name)
                    }
                    None => true,
                })
                .map(|tool| {
                    let schema_value = tool.schema_as_json_value();
                    tracing::trace!(
                        schema = ?schema_value,
                        "Parsing tool input schema for {}",
                        tool.name
                    );

                    let mut tool_spec_builder = ToolSpec::builder();

                    // Preallocate to avoid repeated string growth.
                    let mut registered_name =
                        String::with_capacity(server_name.len() + tool.name.len() + 1);
                    registered_name.push_str(server_name);
                    registered_name.push(':');
                    registered_name.push_str(&tool.name);

                    tool_spec_builder.name(registered_name.clone());
                    if let Some(description) = tool.description {
                        tool_spec_builder.description(description);
                    }

                    match schema_value {
                        serde_json::Value::Null => {}
                        value => {
                            let schema: Schema = serde_json::from_value(value)
                                .context("Failed to parse tool input schema")?;
                            tool_spec_builder.parameters_schema(schema);
                        }
                    }

                    let tool_spec = tool_spec_builder
                        .build()
                        .context("Failed to build tool spec")?;
                    Ok(Box::new(McpTool {
                        client: Arc::clone(&self.service),
                        registered_name,
                        server_tool_name: tool.name.into(),
                        tool_spec,
                    }) as Box<dyn Tool>)
                })
                .collect::<Result<Vec<_>>>()
                .context("Failed to build mcp tool specs")?;
            Ok(tools)
        }
        .await;
        #[cfg(feature = "otel")]
        let result = result.inspect_err(|_| super::record_failure());
        result
    }

    fn name(&self) -> Cow<'_, str> {
        self.name().into()
    }
}

/// Prefix for the names the tools of an MCP server are registered under.
///
/// Uses the name the server reports. Servers that report no name fall back to the toolbox name
/// set with [`LegacyToolbox::with_name`], so several unnamed servers can still be told apart, and
/// then to `mcp`.
fn tool_name_prefix<'a>(server_name: Option<&'a str>, toolbox_name: Option<&'a str>) -> &'a str {
    [server_name, toolbox_name]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|name| !name.is_empty())
        .unwrap_or("mcp")
}

#[derive(Clone)]
struct McpTool {
    client: Arc<RwLock<Option<RunningService<RoleClient, InitializeRequestParams>>>>,
    registered_name: String,
    server_tool_name: String,
    tool_spec: ToolSpec,
}

#[async_trait]
impl Tool for McpTool {
    #[cfg_attr(feature = "otel", tracing::instrument(
        target = "swiftide::gen_ai",
        name = "tools/call",
        skip_all,
        fields(
            otel.kind = "client",
            mcp.method.name = "tools/call",
            otel.name = %format_args!("tools/call {}", self.server_tool_name),
            gen_ai.operation.name = "execute_tool",
            gen_ai.tool.name = %self.server_tool_name,
            error.type,
            otel.status_code
        )
    ))]
    async fn invoke(
        &self,
        _agent_context: &dyn swiftide_core::AgentContext,
        tool_call: &ToolCall,
    ) -> Result<
        swiftide_core::chat_completion::ToolOutput,
        swiftide_core::chat_completion::errors::ToolError,
    > {
        let result = async {
            let args = match tool_call.args() {
                Some(args) => Some(serde_json::from_str(args).map_err(ToolError::WrongArguments)?),
                None => None,
            };

            let mut request = CallToolRequestParams::new(self.server_tool_name.clone());
            if let Some(args) = args {
                request = request.with_arguments(args);
            }

            let Some(service) = &*self.client.read().await else {
                return Err(CommandError::ExecutorError(anyhow::anyhow!(
                    "mcp server is not running"
                ))
                .into());
            };

            let response = service
                .call_tool(request)
                .await
                .context("Failed to call tool")?;

            let rmcp::model::CallToolResult {
                content,
                structured_content,
                is_error,
                ..
            } = response;

            let content = if content.is_empty() {
                structured_content.map(|structured| structured.to_string())
            } else {
                let mut iter = content.into_iter().filter_map(|content| match content {
                    rmcp::model::ContentBlock::Text(text) => Some(text.text),
                    _ => None,
                });
                iter.next().map(|first| {
                    let mut joined = first;
                    for part in iter {
                        joined.push('\n');
                        joined.push_str(&part);
                    }
                    joined
                })
            };

            if is_error.unwrap_or(false) {
                let content = content.unwrap_or_else(|| "Unknown error".to_string());
                return Err(ToolError::Unknown(anyhow::anyhow!(
                    "Failed to execute mcp tool: {content}"
                )));
            }

            match content {
                Some(content) => Ok(content.into()),
                // Some MCP tools may legitimately return no textual or structured content
                // while still being successful (e.g. optional echo with null input).
                None => Ok("Tool executed successfully".into()),
            }
        }
        .await;
        #[cfg(feature = "otel")]
        let result = result.inspect_err(|_| super::record_failure());
        result
    }

    fn name(&self) -> std::borrow::Cow<'_, str> {
        self.registered_name.as_str().into()
    }

    fn tool_spec(&self) -> ToolSpec {
        self.tool_spec.clone()
    }
}
