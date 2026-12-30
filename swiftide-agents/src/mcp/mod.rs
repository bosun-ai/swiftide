//! Connect to an MCP server and use its tools with an agent.
//!
//! Enable the appropriate transport feature on `rmcp` and configure credentials on the
//! transport. Pass a clone to `AgentBuilder::add_toolbox` to keep using the same connection
//! for prompts and resources. Filters affect only agent access to server tools.
//! Use [`McpClient::service`] for subscriptions, completions, instructions and extensions.
//! Supply a custom [`rmcp::ClientHandler`] via [`McpClient::connect_with_handler`] for
//! progress notifications and interactive input. Advertise only capabilities you handle.
#[cfg(test)]
mod interop;
mod prompts;
mod resources;
#[cfg(test)]
mod tests;
mod tools;

use anyhow::{Context as _, Result, ensure};
use rmcp::{
    ClientLifecycleMode, ClientServiceExt, RoleClient, Service,
    model::{
        ClientCapabilities, ClientConfig, Implementation, ProtocolVersion, ServerCapabilities,
    },
    service::RunningService,
    transport::IntoTransport,
};
use std::{sync::Arc, time::Duration};

/// A shared MCP connection. Clones may expose different tools to different agents.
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
    /// Connect with Swiftide's default client identity.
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

    /// Discover a modern server or fall back to the legacy handshake.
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
    /// Use a service with an existing connection and lifecycle.
    pub fn from_running_service(service: RunningService<RoleClient, H>) -> Self {
        Self {
            service: Arc::new(service),
            options: Arc::default(),
        }
    }

    /// Access the SDK directly, outside the agent's filters and request timeout.
    pub fn service(&self) -> &RunningService<RoleClient, H> {
        &self.service
    }

    /// Override the server name used to prefix agent tools.
    #[must_use]
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        Arc::make_mut(&mut self.options).name = Some(name.into());
        self
    }

    /// Limit each Swiftide operation, including all pages or input rounds. Default is no timeout.
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        Arc::make_mut(&mut self.options).timeout = Some(timeout);
        self
    }

    /// Signal shutdown for all clones, including in-flight requests.
    pub fn cancel(&self) {
        self.service.cancellation_token().cancel();
    }

    fn supports(&self, check: impl FnOnce(&ServerCapabilities) -> bool) -> bool {
        self.service
            .peer_info()
            .is_some_and(|info| check(&info.capabilities))
    }

    async fn request<T>(
        &self,
        future: impl Future<Output = Result<T, rmcp::ServiceError>>,
    ) -> Result<T> {
        ensure!(!self.service.is_closed(), "MCP connection closed");
        if let Some(timeout) = self.options.timeout {
            Ok(tokio::time::timeout(timeout, future)
                .await
                .context("MCP request timed out")??)
        } else {
            Ok(future.await?)
        }
    }
}
