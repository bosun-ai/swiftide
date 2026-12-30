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
    /// Enable only for servers whose resources the agent may access.
    #[must_use]
    pub fn with_resource_tools(mut self) -> Self {
        Arc::make_mut(&mut self.options).resources = true;
        self
    }

    /// List resources across all pages.
    ///
    /// # Errors
    /// Returns request failures.
    pub async fn list_resources(&self) -> Result<Vec<Resource>> {
        if !self.supports(|caps| caps.resources.is_some()) {
            return Ok(vec![]);
        }
        self.request(self.service.list_all_resources()).await
    }

    /// List resource templates across all pages.
    ///
    /// # Errors
    /// Returns request failures.
    pub async fn list_resource_templates(&self) -> Result<Vec<ResourceTemplate>> {
        if !self.supports(|caps| caps.resources.is_some()) {
            return Ok(vec![]);
        }
        self.request(self.service.list_all_resource_templates())
            .await
    }

    /// Read a resource by URI.
    ///
    /// # Errors
    /// Returns an error for unsupported resources or a failed request.
    pub async fn read_resource(&self, uri: impl Into<String>) -> Result<ReadResourceResult> {
        ensure!(
            self.supports(|caps| caps.resources.is_some()),
            "Server does not support resources"
        );
        self.request(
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
