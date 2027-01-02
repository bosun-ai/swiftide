use super::{Filter, McpClient, resources};
use anyhow::{Context as _, Result, ensure};
use async_trait::async_trait;
#[cfg(feature = "otel")]
use futures_util::TryFutureExt as _;
use rmcp::{
    RoleClient, Service,
    model::{self, CallToolRequestParams, CallToolResult, ContentBlock, JsonObject},
};
use serde_json::json;
use std::{borrow::Cow, collections::HashSet, sync::Arc};
use swiftide_core::{
    AgentContext, Tool, ToolBox,
    chat_completion::{ToolCall, ToolOutput, ToolSpec, errors::ToolError},
};

impl<H: Service<RoleClient>> McpClient<H> {
    /// Expose only the listed server tools to the agent. Names are exact and case-sensitive.
    ///
    /// Call this before registering the client. An empty list hides all server tools.
    /// Replaces any previous filter. Direct requests and opt-in resource tools are unaffected.
    #[must_use]
    pub fn allow(mut self, names: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Arc::make_mut(&mut self.options).filter =
            Some(Filter::Allow(names.into_iter().map(Into::into).collect()));
        self
    }

    /// Hide the listed server tools from the agent. Match exact names before prefixing.
    /// Replaces any previous filter. New server tools are visible unless explicitly denied.
    #[must_use]
    pub fn deny(mut self, names: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Arc::make_mut(&mut self.options).filter =
            Some(Filter::Deny(names.into_iter().map(Into::into).collect()));
        self
    }

    /// List all pages of tools with original schemas and metadata, regardless of agent filters.
    /// Returns an empty list when the server does not advertise tools. To inspect what
    /// the agent will see, call [`swiftide_core::ToolBox::available_tools`] instead.
    ///
    /// # Errors
    /// Returns request failures.
    pub async fn list_tools(&self) -> Result<Vec<model::Tool>> {
        if !self.supports(|caps| caps.tools.is_some()) {
            return Ok(vec![]);
        }
        self.request(
            #[cfg(feature = "otel")]
            super::request_span("tools/list", None),
            self.service.list_all_tools(),
        )
        .await
    }

    /// Call a tool by its original name with an optional JSON object of arguments.
    ///
    /// A successful request can still report a tool failure. Inspect `is_error` before
    /// consuming the result. The agent integration converts such failures to tool errors
    /// so they count toward the retry limit. Direct calls preserve all response blocks.
    ///
    /// ```no_run
    /// use serde_json::json;
    /// use swiftide_agents::mcp::McpClient;
    ///
    /// # async fn example(client: &McpClient) -> anyhow::Result<()> {
    /// let args = serde_json::from_value(json!({"a": 7, "b": 6}))?;
    /// let result = client.call_tool("get-sum", Some(args)).await?;
    /// anyhow::ensure!(result.is_error != Some(true), "Sum failed");
    /// println!("{:?}", result.content);
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    /// Returns an error for unsupported tools or a failed request.
    pub async fn call_tool(
        &self,
        name: impl Into<String>,
        arguments: Option<JsonObject>,
    ) -> Result<CallToolResult> {
        let name = name.into();
        self.send_tool_call(
            #[cfg(feature = "otel")]
            super::request_span("tools/call", Some(&name)),
            name,
            arguments,
        )
        .await
    }

    async fn send_tool_call(
        &self,
        #[cfg(feature = "otel")] span: tracing::Span,
        name: String,
        arguments: Option<JsonObject>,
    ) -> Result<CallToolResult> {
        if !self.supports(|caps| caps.tools.is_some()) {
            #[cfg(feature = "otel")]
            span.record("error.type", "unsupported_capability")
                .record("otel.status_code", "ERROR");
            anyhow::bail!("Server does not support tools");
        }
        let mut params = CallToolRequestParams::new(name);
        params.arguments = arguments;
        let call = self.service.call_tool(params);
        #[cfg(feature = "otel")]
        let call = call.inspect_ok(|result| {
            if result.is_error == Some(true) {
                super::record_failure("tool_error");
            }
        });
        self.request(
            #[cfg(feature = "otel")]
            span,
            call,
        )
        .await
    }
}

#[derive(Clone)]
enum Action {
    Call { original: String, wrapped: bool },
    List,
    Templates,
    Read,
}

struct AgentTool<H: Service<RoleClient>> {
    client: McpClient<H>,
    spec: ToolSpec,
    action: Action,
}

impl<H: Service<RoleClient>> Clone for AgentTool<H> {
    fn clone(&self) -> Self {
        Self {
            client: self.client.clone(),
            spec: self.spec.clone(),
            action: self.action.clone(),
        }
    }
}

fn registered_name(server: &str, tool: &str) -> String {
    let sanitize = |c: char| {
        if c.is_ascii_alphanumeric() || c == '-' {
            c
        } else {
            '_'
        }
    };
    let prefix_len = 63_usize.saturating_sub(tool.chars().count()).max(1);
    server
        .chars()
        .take(prefix_len)
        .chain(['_'])
        .chain(tool.chars())
        .take(64)
        .map(sanitize)
        .collect()
}

// A strict function schema cannot express arbitrary maps. In that case the model
// supplies the original JSON object as a string and we decode it before dispatch.
fn server_tool_spec(
    prefix: &str,
    name: &str,
    description: Option<&str>,
    input: Arc<JsonObject>,
) -> Result<(ToolSpec, bool)> {
    let mut spec = ToolSpec {
        name: registered_name(prefix, name),
        description: description.unwrap_or(name).to_owned(),
        parameters_schema: Some(schemars::Schema::try_from(serde_json::Value::Object(
            Arc::unwrap_or_clone(input),
        ))?),
    };
    if spec.strict_parameters_schema().is_ok() {
        return Ok((spec, false));
    }
    let schema = serde_json::to_string(&spec.parameters_schema)?;
    spec.parameters_schema = Some(schemars::Schema::try_from(json!({
        "type":"object",
        "properties":{
            "arguments":{
                "type":"string",
                "description":format!("JSON object matching {schema}")
            }
        },
        "required":["arguments"]
    }))?);
    Ok((spec, true))
}

#[async_trait]
impl<H: Service<RoleClient>> ToolBox for McpClient<H> {
    fn name(&self) -> Cow<'_, str> {
        if let Some(name) = self
            .options
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return name.into();
        }
        self.service
            .peer_info()
            .as_ref()
            .and_then(|p| p.server_info.as_ref())
            .map(|s| s.name.trim())
            .filter(|s| !s.is_empty())
            .map_or(Cow::Borrowed("mcp"), |s| Cow::Owned(s.to_owned()))
    }

    async fn available_tools(&self) -> Result<Vec<Box<dyn Tool>>> {
        let prefix = self.name();
        let mut tools = Vec::new();
        let mut names = HashSet::new();
        let mut register = |spec: ToolSpec, action: Action| -> Result<()> {
            ensure!(
                names.insert(spec.name.clone()),
                "MCP tools conflict after renaming: {}",
                spec.name
            );
            tools.push(Box::new(AgentTool {
                client: self.clone(),
                spec,
                action,
            }) as Box<dyn Tool>);
            Ok(())
        };
        for tool in self.list_tools().await? {
            let original = tool.name.into_owned();
            match &self.options.filter {
                Some(Filter::Allow(list)) if !list.contains(&original) => continue,
                Some(Filter::Deny(list)) if list.contains(&original) => continue,
                _ => {}
            }
            let (spec, wrapped) = server_tool_spec(
                &prefix,
                &original,
                tool.description.as_deref(),
                tool.input_schema,
            )?;
            register(spec, Action::Call { original, wrapped })?;
        }
        if self.options.resources && self.supports(|caps| caps.resources.is_some()) {
            for (name, description, action) in [
                (
                    "list_resources",
                    "List available MCP resources",
                    Action::List,
                ),
                (
                    "list_resource_templates",
                    "List MCP resource URI templates",
                    Action::Templates,
                ),
                ("read_resource", "Read an MCP resource by URI", Action::Read),
            ] {
                let mut builder = ToolSpec::builder();
                builder
                    .name(registered_name(&prefix, name))
                    .description(description);
                if matches!(action, Action::Read) {
                    builder.parameters_schema(schemars::Schema::try_from(json!({
                        "type": "object",
                        "properties": {"uri": {"type": "string"}},
                        "required": ["uri"]
                    }))?);
                }
                register(builder.build()?, action)?;
            }
        }
        Ok(tools)
    }
}

#[async_trait]
impl<H: Service<RoleClient>> Tool for AgentTool<H> {
    fn name(&self) -> Cow<'_, str> {
        self.spec.name.as_str().into()
    }
    fn tool_spec(&self) -> ToolSpec {
        self.spec.clone()
    }
    async fn invoke(
        &self,
        _context: &dyn AgentContext,
        call: &ToolCall,
    ) -> Result<ToolOutput, ToolError> {
        let args: Option<JsonObject> = call.args().map(serde_json::from_str).transpose()?;
        let field = |key: &str| {
            args.as_ref()
                .and_then(|a| a.get(key)?.as_str())
                .with_context(|| format!("Expected string argument {key}"))
        };
        let text = match &self.action {
            Action::Call { original, wrapped } => {
                let arguments = if *wrapped {
                    Some(serde_json::from_str(field("arguments")?)?)
                } else {
                    args
                };
                let result = self
                    .client
                    .send_tool_call(
                        #[cfg(feature = "otel")]
                        super::adapter_span(original),
                        original.clone(),
                        arguments,
                    )
                    .await?;
                let failed = result.is_error.unwrap_or_default();
                let text = render(result);
                if failed {
                    return Err(ToolError::unknown(anyhow::anyhow!(
                        "{original} failed: {text}"
                    )));
                }
                text
            }
            Action::List => {
                let mut resources = self.client.list_resources().await?;
                for resource in &mut resources {
                    resource.meta = None;
                    resource.icons = None;
                }
                serde_json::to_string(&resources)?
            }
            Action::Templates => {
                let mut templates = self.client.list_resource_templates().await?;
                for template in &mut templates {
                    template.meta = None;
                    template.icons = None;
                }
                serde_json::to_string(&templates)?
            }
            Action::Read => self
                .client
                .read_resource(field("uri")?)
                .await?
                .contents
                .into_iter()
                .map(resources::render)
                .collect::<Vec<_>>()
                .join("\n"),
        };
        Ok(ToolOutput::text(text))
    }
}

fn render(result: CallToolResult) -> String {
    let mut parts: Vec<String> = result
        .content
        .into_iter()
        .map(|block| match block {
            ContentBlock::Text(t) => t.text,
            ContentBlock::Image(i) => format!("[Image ({})]", i.mime_type),
            ContentBlock::Audio(a) => format!("[Audio ({})]", a.mime_type),
            ContentBlock::Resource(r) => resources::render(r.resource),
            ContentBlock::ResourceLink(r) => format!("{} ({})", r.name, r.uri),
            _ => "[Unsupported MCP content]".into(),
        })
        .collect();
    if let Some(value) = result.structured_content {
        let json = value.to_string();
        if !parts.contains(&json) {
            parts.push(json);
        }
    }
    if parts.is_empty() && result.is_error == Some(true) {
        return "MCP tool failed".into();
    }
    parts.join("\n")
}
