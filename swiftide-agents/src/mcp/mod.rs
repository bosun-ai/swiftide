//! Use the Model Context Protocol (MCP) to call tools and load context from a server.
//!
//! Enable the `mcp` feature and import `swiftide::agents::mcp::McpClient` or
//! `swiftide_agents::mcp::McpClient`. Import transports and protocol types from the re-exported
//! [`rmcp`] crate. The `mcp` feature includes child process stdio. Enable `mcp-http`
//! for Streamable HTTP with TLS. Both features work without a direct SDK dependency.
//!
//! Existing agents may keep using the deprecated `tools::mcp::McpToolbox` API.
//! When switching to [`McpClient`], use [`McpClient::connect`] instead of
//! `try_from_transport`, keep the value returned by each configuration method,
//! and update saved tool names from `server:tool` to `server_tool`.
//! [`McpClient::cancel`] signals shutdown synchronously.
//!
//! # Share a connection with an agent
//!
//! This example starts a local server with Node.js 24+ and npm. Only run trusted commands.
//! A child process inherits the environment unless you configure it otherwise.
//!
//! ```no_run
//! use swiftide_agents::mcp::rmcp::transport::TokioChildProcess;
//! use swiftide_agents::{Agent, mcp::McpClient};
//! use swiftide_core::chat_completion::ChatCompletion;
//! use tokio::process::Command;
//!
//! # async fn example(llm: &(impl ChatCompletion + Clone + 'static)) -> anyhow::Result<()> {
//! let mut command = Command::new("npx");
//! command.env_remove("OPENAI_API_KEY").args(["-y", "@modelcontextprotocol/server-everything@2.5.1"]);
//! let client = McpClient::connect(TokioChildProcess::new(command)?).await?;
//! let mut agent = Agent::builder()
//!     .llm(llm)
//!     .add_toolbox(client.clone().with_name("demo").allow(["get-sum"]))
//!     .build()?;
//! agent.query("Use demo_get-sum to add 7 and 6.").await?;
//! let prompts = client.list_prompts().await?;
//! # Ok(()) }
//! ```
//!
//! # Choose what the agent can access
//!
//! By default the agent sees all server tools. [`McpClient::allow`] and [`McpClient::deny`]
//! filter original server names. The agent sees `server_tool` names limited to 64 ASCII
//! characters. Unsupported characters become underscores. Discovery fails if two names
//! collide within the same client. Use [`McpClient::with_name`] to distinguish servers.
//!
//! Prompts and resources stay under application control. Use [`McpClient::get_prompt`]
//! for a user-selected prompt or [`McpClient::read_resource`] to load context. Only enable
//! [`McpClient::with_resource_tools`] when the agent may browse and read server resources.
//! Tool filters do not restrict direct client requests or resource access.
//!
//! # Streamable HTTP
//!
//! Enable `mcp-http` on Swiftide. Configure authentication on the transport. Pass a raw bearer
//! token from your environment.
//!
//! ```no_run
//! use swiftide_agents::mcp::rmcp::transport::{
//!     StreamableHttpClientTransport, streamable_http_client::StreamableHttpClientTransportConfig,
//! };
//! use swiftide_agents::mcp::McpClient;
//!
//! # async fn example() -> anyhow::Result<()> {
//! let config = StreamableHttpClientTransportConfig::with_uri(std::env::var("MCP_URL")?)
//!     .auth_header(std::env::var("MCP_TOKEN")?);
//! let client = McpClient::connect(StreamableHttpClientTransport::from_config(config)).await?;
//! for resource in client.list_resources().await? {
//!     println!("{}", resource.uri);
//! }
//! # Ok(()) }
//! ```
#[cfg(test)]
mod interop;
pub(crate) mod legacy;
mod prompts;
mod resources;
#[cfg(test)]
mod tests;
mod tools;

/// The MCP SDK used by [`McpClient`], including transports, handlers and protocol types.
#[doc(no_inline)]
pub use rmcp;

use anyhow::{Context as _, Result};
use rmcp::{
    ClientLifecycleMode, ClientServiceExt, RoleClient, Service,
    model::{
        ClientCapabilities, ClientConfig, Implementation, ProtocolVersion, ServerCapabilities,
    },
    service::RunningService,
    transport::IntoTransport,
};
use std::{sync::Arc, time::Duration};

/// A shared MCP connection that implements [`swiftide_core::ToolBox`].
///
/// Cloning shares the running service. Changing a clone's name, filters, timeout or
/// resource access leaves the other clones' settings unchanged. [`Self::cancel`] stops
/// the shared service for every clone, including tools already registered with an agent.
///
/// When a server schema cannot be represented as strict function parameters, the agent
/// supplies a JSON string in the `arguments` field. Direct calls always use the original
/// schema. Agent results combine text and structured JSON with resource links and embedded
/// text. Binary content is described by type. Use [`Self::call_tool`] for the original data.
pub struct McpClient<H: Service<RoleClient> = ClientConfig> {
    service: Arc<RunningService<RoleClient, H>>,
    options: Arc<Options>,
}

#[derive(Clone, Default)]
struct Options {
    name: Option<String>,
    filter: Option<Filter>,
    resources: bool,
    timeout: Option<Duration>,
}

#[derive(Clone)]
enum Filter {
    Allow(Vec<String>),
    Deny(Vec<String>),
}

impl<H: Service<RoleClient>> Clone for McpClient<H> {
    fn clone(&self) -> Self {
        Self {
            service: self.service.clone(),
            options: self.options.clone(),
        }
    }
}

impl McpClient {
    /// Connect with Swiftide's default identity and no optional client capabilities.
    ///
    /// Try discovery with MCP `2026-07-28` and fall back to the `2025-11-25` handshake
    /// for legacy servers. Wrap this future in [`tokio::time::timeout`] to limit startup.
    ///
    /// # Errors
    /// Returns transport and negotiation failures.
    pub async fn connect<E: std::error::Error + Send + Sync + 'static, A>(
        transport: impl IntoTransport<RoleClient, E, A>,
    ) -> Result<Self> {
        Self::connect_with_handler(
            transport,
            ClientConfig::new(
                ClientCapabilities::default(),
                Implementation::new("swiftide", env!("CARGO_PKG_VERSION")),
            ),
        )
        .await
    }

    /// Connect with a custom [`rmcp::ClientHandler`] using the same lifecycle as [`Self::connect`].
    ///
    /// Use the handler for progress notifications or interactive input. Advertise only
    /// capabilities the application implements.
    ///
    /// # Errors
    /// Returns transport and negotiation failures.
    pub async fn connect_with_handler<
        H: Service<RoleClient>,
        E: std::error::Error + Send + Sync + 'static,
        A,
    >(
        transport: impl IntoTransport<RoleClient, E, A>,
        handler: H,
    ) -> Result<McpClient<H>> {
        let service = handler
            .serve_with_lifecycle(
                transport,
                ClientLifecycleMode::Auto {
                    preferred_versions: vec![ProtocolVersion::V_2026_07_28],
                    legacy_version: Some(ProtocolVersion::V_2025_11_25),
                },
            )
            .await?;
        Ok(McpClient::from_running_service(service))
    }
}

impl<H: Service<RoleClient>> McpClient<H> {
    /// Take ownership of an already connected SDK service without negotiating again.
    /// Use this when the caller needs to select the SDK lifecycle or client configuration.
    pub fn from_running_service(service: RunningService<RoleClient, H>) -> Self {
        Self {
            service: Arc::new(service),
            options: Arc::default(),
        }
    }

    /// Borrow the running SDK service for subscriptions, completions or server instructions.
    /// Requests through this reference bypass Swiftide filters and timeouts.
    pub fn service(&self) -> &RunningService<RoleClient, H> {
        &self.service
    }

    /// Override the prefix for agent tools. An empty or whitespace-only name uses the
    /// name reported by the server, falling back to `mcp` if the server has no name.
    #[must_use]
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        Arc::make_mut(&mut self.options).name = Some(name.into());
        self
    }

    /// Limit each Swiftide request, including all pages or input rounds, to this duration.
    /// Defaults to no timeout. A timeout does not close the client or undo server side effects.
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        Arc::make_mut(&mut self.options).timeout = Some(timeout);
        self
    }

    /// Signal shutdown for all clones, including in-flight requests.
    /// This is safe to repeat and returns without waiting for transport cleanup.
    pub fn cancel(&self) {
        self.service.cancellation_token().cancel();
    }

    fn supports(&self, check: impl FnOnce(&ServerCapabilities) -> bool) -> bool {
        self.service
            .peer_info()
            .is_some_and(|info| check(&info.capabilities))
    }

    fn request<T>(
        &self,
        #[cfg(feature = "otel")] span: tracing::Span,
        future: impl Future<Output = Result<T, rmcp::ServiceError>>,
    ) -> impl Future<Output = Result<T>> {
        let request = async move {
            if self.service.is_closed() {
                Err(anyhow::anyhow!("MCP connection closed"))
            } else if let Some(timeout) = self.options.timeout {
                tokio::time::timeout(timeout, future)
                    .await
                    .context("MCP request timed out")
                    .and_then(|response| response.map_err(Into::into))
            } else {
                future.await.map_err(Into::into)
            }
        };
        #[cfg(feature = "otel")]
        let request = {
            use futures_util::TryFutureExt as _;
            use tracing::Instrument as _;
            request.inspect_err(record_request_error).instrument(span)
        };
        request
    }
}

#[cfg(feature = "otel")]
fn request_span(method: &'static str, name: Option<&str>) -> tracing::Span {
    use tracing::field::Empty;
    let tool = method == "tools/call";
    tracing::info_span!(target: "swiftide::gen_ai", "mcp",
        otel.kind = "client",
        otel.name = %format_args!("{method}{}{}", if name.is_some() { " " } else { "" }, name.unwrap_or_default()),
        mcp.method.name = method,
        gen_ai.operation.name = tool.then_some("execute_tool"),
        gen_ai.tool.name = name.filter(|_| tool),
        gen_ai.prompt.name = name.filter(|_| method == "prompts/get"),
        rpc.status_code = Empty,
        otel.status_code = Empty,
        error.type = Empty
    )
}

#[cfg(feature = "otel")]
fn adapter_span(name: &str) -> tracing::Span {
    // Only the adapter knows this RPC implements the surrounding tool. A tool
    // using the public MCP client can issue many independent requests.
    let span = tracing::Span::current();
    if span
        .metadata()
        .is_some_and(|m| m.target() == "swiftide::gen_ai" && m.name() == "tool")
    {
        span.record("mcp.method.name", "tools/call");
        span
    } else {
        request_span("tools/call", Some(name))
    }
}

#[cfg(feature = "otel")]
fn record_request_error(error: &anyhow::Error) {
    use rmcp::ServiceError;
    match error.downcast_ref::<ServiceError>() {
        Some(ServiceError::McpError(data)) => {
            let code = data.code.0.to_string();
            tracing::Span::current().record("rpc.status_code", code.as_str());
            record_failure(&code);
        }
        Some(ServiceError::Timeout { .. }) => record_failure("timeout"),
        Some(ServiceError::TransportClosed) => record_failure("transport_closed"),
        Some(ServiceError::TransportSend(_)) => record_failure("transport_send"),
        _ if error.is::<tokio::time::error::Elapsed>() => record_failure("timeout"),
        _ => record_failure("_OTHER"),
    }
}

#[cfg(feature = "otel")]
fn record_failure(kind: &str) {
    tracing::Span::current()
        .record("otel.status_code", "ERROR")
        .record("error.type", kind);
}
