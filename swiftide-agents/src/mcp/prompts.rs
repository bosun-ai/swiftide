use super::McpClient;
use anyhow::{Result, ensure};
use rmcp::{
    RoleClient, Service,
    model::{GetPromptRequestParams, GetPromptResult, JsonObject, Prompt},
};

impl<H: Service<RoleClient>> McpClient<H> {
    /// Discover user-selectable prompts across all pages.
    ///
    /// # Errors
    /// Returns request failures.
    pub async fn list_prompts(&self) -> Result<Vec<Prompt>> {
        if !self.supports(|caps| caps.prompts.is_some()) {
            return Ok(vec![]);
        }
        self.request(self.service.list_all_prompts()).await
    }

    /// Resolve a selected prompt. Preserve message order and roles when adding the
    /// returned messages to your conversation. Review server content before use.
    ///
    /// For example, add a trusted text-only prompt to an agent context.
    ///
    /// ```no_run
    /// use rmcp::model::{ContentBlock, Role};
    /// use swiftide_agents::mcp::McpClient;
    /// use swiftide_core::{AgentContext, chat_completion::ChatMessage};
    ///
    /// # async fn example(client: &McpClient, context: &dyn AgentContext) -> anyhow::Result<()> {
    /// let prompt = client.get_prompt("review", None).await?;
    /// let mut messages = Vec::new();
    /// for message in prompt.messages {
    ///     let ContentBlock::Text(text) = message.content else {
    ///         anyhow::bail!("Expected a text prompt");
    ///     };
    ///     messages.push(match message.role {
    ///         Role::User => ChatMessage::User(text.text),
    ///         Role::Assistant => ChatMessage::Assistant(Some(text.text), None),
    ///     });
    /// }
    /// context.add_messages(messages).await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    /// Returns an error for unsupported prompts or a failed request.
    pub async fn get_prompt(
        &self,
        name: impl Into<String>,
        arguments: Option<JsonObject>,
    ) -> Result<GetPromptResult> {
        ensure!(
            self.supports(|caps| caps.prompts.is_some()),
            "Server does not support prompts"
        );
        let mut params = GetPromptRequestParams::new(name);
        params.arguments = arguments;
        self.request(self.service.get_prompt(params)).await
    }
}
