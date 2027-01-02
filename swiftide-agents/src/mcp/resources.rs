use super::McpClient;
use anyhow::{Result, ensure};
use rmcp::{
    RoleClient, Service,
    model::{
        ReadResourceRequestParams, ReadResourceResult, Resource, ResourceContents, ResourceTemplate,
    },
};
use std::sync::Arc;

impl<H: Service<RoleClient>> McpClient<H> {
    /// Allow the model to list and read resources independently of tool filters.
    /// Disabled by default. When resources are advertised, this registers
    /// `list_resources`, `list_resource_templates` and `read_resource` with the same
    /// prefix as other tools. The model can request any URI the server permits.
    /// Resource contents are fetched only on demand.
    #[must_use]
    pub fn with_resource_tools(mut self) -> Self {
        Arc::make_mut(&mut self.options).resources = true;
        self
    }

    /// List resource descriptions across all pages without reading their contents.
    /// Returns an empty list when the server does not advertise resources.
    ///
    /// # Errors
    /// Returns request failures.
    pub async fn list_resources(&self) -> Result<Vec<Resource>> {
        if !self.supports(|caps| caps.resources.is_some()) {
            return Ok(vec![]);
        }
        self.request(
            #[cfg(feature = "otel")]
            super::request_span("resources/list", None),
            self.service.list_all_resources(),
        )
        .await
    }

    /// List URI templates across all pages. Returns an empty list when resources are
    /// unsupported. Expand a template before passing its URI to [`Self::read_resource`].
    ///
    /// # Errors
    /// Returns request failures.
    pub async fn list_resource_templates(&self) -> Result<Vec<ResourceTemplate>> {
        if !self.supports(|caps| caps.resources.is_some()) {
            return Ok(vec![]);
        }
        self.request(
            #[cfg(feature = "otel")]
            super::request_span("resources/templates/list", None),
            self.service.list_all_resource_templates(),
        )
        .await
    }

    /// Read all contents at a concrete URI, including text and binary data.
    /// This direct operation does not require [`Self::with_resource_tools`].
    ///
    /// ```no_run
    /// use swiftide_agents::mcp::rmcp::model::ResourceContents;
    /// use swiftide_agents::mcp::McpClient;
    ///
    /// # async fn example(client: &McpClient) -> anyhow::Result<()> {
    /// let resource = client.read_resource("demo://resource/dynamic/text/17").await?;
    /// for part in resource.contents {
    ///     if let ResourceContents::TextResourceContents { text, .. } = part {
    ///         println!("{text}");
    ///     }
    /// }
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    /// Returns an error for unsupported resources or a failed request.
    pub async fn read_resource(&self, uri: impl Into<String>) -> Result<ReadResourceResult> {
        ensure!(
            self.supports(|caps| caps.resources.is_some()),
            "Server does not support resources"
        );
        self.request(
            #[cfg(feature = "otel")]
            super::request_span("resources/read", None),
            self.service
                .read_resource(ReadResourceRequestParams::new(uri)),
        )
        .await
    }
}

pub(super) fn render(contents: ResourceContents) -> String {
    match contents {
        ResourceContents::TextResourceContents { uri, text, .. } => format!("{uri}\n{text}"),
        ResourceContents::BlobResourceContents { uri, mime_type, .. } => format!(
            "[Binary resource {uri} ({})]",
            mime_type.as_deref().unwrap_or("application/octet-stream")
        ),
        _ => "[Unsupported MCP resource]".into(),
    }
}
