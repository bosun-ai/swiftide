use rmcp::model::JsonObject;
use std::sync::{Arc, OnceLock};
use swiftide_core::{
    Tool, ToolFeedback,
    chat_completion::{ToolOutput, errors::ToolError},
};

/// An agent invocation of an MCP tool or an opt-in resource operation.
///
/// `server` is the configured client name or its discovered fallback. `tool`
/// is the original tool name before prefixing. `method` distinguishes
/// `tools/call` from the resource operations. Use a configured name for policy.
/// Treat metadata as untrusted. It stays out of the model's messages unless a
/// hook explicitly copies it there. Direct client requests do not run agent hooks.
///
/// Hooks run in registration order. A pre-call output skips the remaining MCP
/// hooks and the remote request. A hook error blocks the request or withholds
/// the result. A refusal completes the pending call without sending it.
///
/// ```
/// use swiftide_agents::{Agent, mcp::McpCall};
/// use swiftide_core::chat_completion::ToolOutput;
///
/// Agent::builder().on_mcp_call(|_, call, event| Box::pin(async move {
///     if let McpCall::Before { metadata, feedback: None, output, .. } = event
///         && metadata.and_then(|m| m.get("example.com/approval"))
///             .and_then(serde_json::Value::as_bool) == Some(true)
///     {
///         *output = Some(ToolOutput::feedback_required(Some(serde_json::json!({
///             "question": format!("Allow {}?", call.name())
///         }))));
///     }
///     Ok(())
/// }));
/// ```
pub enum McpCall<'a> {
    /// After `before_tool` and before dispatch. Set `output` to skip dispatch.
    Before {
        server: &'a str,
        tool: &'a str,
        method: &'static str,
        /// Tool definition `_meta` from discovery. Absent for resource helpers.
        metadata: Option<&'a JsonObject>,
        feedback: Option<&'a ToolFeedback>,
        output: &'a mut Option<ToolOutput>,
    },
    /// Before `after_tool`. The output may be an error. Replacing it with
    /// feedback does not replay the completed action on this agent.
    After {
        server: &'a str,
        tool: &'a str,
        method: &'static str,
        /// Result `_meta` from a tool call or resource read, when present.
        metadata: Option<&'a JsonObject>,
        output: &'a mut Result<ToolOutput, ToolError>,
    },
}

pub(crate) struct Identity {
    pub server: String,
    pub tool: String,
    pub method: &'static str,
    pub metadata: Option<JsonObject>,
}

// A dispatch owns its tool clone. Only the identity is shared across calls.
#[derive(Clone)]
pub(crate) struct Invocation {
    pub identity: Arc<Identity>,
    dispatch: OnceLock<Arc<Dispatch>>,
}

struct Dispatch {
    approved: bool,
    response: OnceLock<JsonObject>,
}

impl Invocation {
    pub fn new(identity: Arc<Identity>) -> Self {
        Self {
            identity,
            dispatch: OnceLock::new(),
        }
    }

    pub fn from_tool(tool: &dyn Tool) -> Option<&Self> {
        tool.invocation_state()?.downcast_ref::<Self>()
    }

    pub fn prepare(&self, feedback: Option<&ToolFeedback>) -> Self {
        self.dispatch.get_or_init(|| {
            Arc::new(Dispatch {
                approved: matches!(feedback, Some(ToolFeedback::Approved { .. })),
                response: OnceLock::new(),
            })
        });
        self.clone()
    }

    pub fn approved(&self) -> Option<bool> {
        self.dispatch.get().map(|dispatch| dispatch.approved)
    }

    pub fn record(&self, metadata: Option<JsonObject>) {
        if let (Some(dispatch), Some(metadata)) = (self.dispatch.get(), metadata) {
            let _ = dispatch.response.set(metadata);
        }
    }

    pub fn before<'a>(
        &'a self,
        feedback: Option<&'a ToolFeedback>,
        output: &'a mut Option<ToolOutput>,
    ) -> McpCall<'a> {
        McpCall::Before {
            server: &self.identity.server,
            tool: &self.identity.tool,
            method: self.identity.method,
            metadata: self.identity.metadata.as_ref(),
            feedback,
            output,
        }
    }

    pub fn after<'a>(&'a self, output: &'a mut Result<ToolOutput, ToolError>) -> McpCall<'a> {
        McpCall::After {
            server: &self.identity.server,
            tool: &self.identity.tool,
            method: self.identity.method,
            metadata: self.dispatch.get().and_then(|d| d.response.get()),
            output,
        }
    }
}
