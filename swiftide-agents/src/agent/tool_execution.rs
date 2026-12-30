//! Execute a turn's tool calls in parallel and record results in assistant order.
//! The loop waits for the batch. Hooks run on the caller's agent so their changes
//! are visible before the next completion.

use crate::{
    Agent,
    errors::AgentError,
    hooks::{Hook, HookTypes},
    invoke_hooks,
    state::{State, StopReason},
};
use std::{
    collections::{HashMap, HashSet},
    hash::{DefaultHasher, Hash as _, Hasher as _},
    sync::Arc,
};
use swiftide_core::{
    AgentContext, ToolFeedback,
    chat_completion::{ChatMessage, Tool, ToolCall, ToolOutput, errors::ToolError},
};
use tracing::{Instrument, debug};

#[derive(Default)]
pub(super) struct ToolExecution {
    // Reading feedback consumes it. Keep it until the async hooks finish.
    #[cfg(feature = "mcp")]
    mcp_feedback: HashMap<ExecutionKey, ToolFeedback>,
    retries: HashMap<u64, usize>,
    tools: HashMap<ExecutionKey, DispatchedTool>,
    stopped: bool,
    terminal_error: Option<Box<(ToolCall, ToolError)>>,
}

// ToolCall hashes name and arguments for retries. Executions with identical
// arguments also need their ID in the hash to avoid a single crowded bucket.
#[derive(Clone, PartialEq, Eq)]
struct ExecutionKey(Arc<ToolCall>);

impl std::hash::Hash for ExecutionKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        (self.0.id(), self.0.as_ref()).hash(state);
    }
}

/// The loop decides whether a queued user message can start a new turn.
pub(super) enum Resume {
    Ready,
    Stopped,
    AwaitingFeedback,
}

impl Agent {
    /// Recover the previous turn before the loop starts.
    pub(super) async fn resume_tools(&mut self) -> Result<Resume, AgentError> {
        let history = self.history().await?;
        let pending = pending_tool_calls(&history);
        self.execution.reconcile(&history, &pending);
        drop(history);
        if pending.is_empty() && self.execution.terminal_error.is_none() && !self.execution.stopped
        {
            return Ok(Resume::Ready);
        }

        // Keep an earlier sibling's stop. Otherwise run the pending calls with
        // normal stop semantics, restoring the old state on cancellation.
        let previous =
            (!self.execution.stopped).then(|| std::mem::replace(&mut self.state, State::Running));
        let mut agent = scopeguard::guard(self, |agent| {
            if agent.is_running()
                && let Some(previous) = previous
            {
                agent.state = previous;
            }
        });

        let feedback = agent.run_tools(&pending).await?;
        let remaining = pending_tool_calls(&agent.history().await?);
        if remaining.is_empty() {
            return Ok(if agent.is_stopped() {
                Resume::Stopped
            } else {
                Resume::Ready
            });
        }
        // An earlier tool may own the stop reason while a sibling awaits feedback.
        if remaining.iter().eq(feedback) {
            return Ok(Resume::AwaitingFeedback);
        }
        Err(AgentError::UnfulfilledToolCalls)
    }

    /// A hook may have restored tool calls since the initial resume.
    pub(super) async fn run_pending_tools(
        &mut self,
        messages: &[ChatMessage],
    ) -> Result<bool, AgentError> {
        let calls = pending_tool_calls(messages);
        if calls.is_empty() {
            return Ok(false);
        }
        self.run_tools(&calls).await?;
        Ok(true)
    }

    async fn dispatch_tool(
        &mut self,
        execution: &mut ToolExecution,
        key: &ExecutionKey,
        call: &ToolCall,
    ) {
        let tool = self
            .tools()
            .iter()
            .find(|t| t.name() == call.name())
            .cloned();
        let context = Arc::clone(&self.context);
        invoke_hooks!(BeforeTool, self, call);
        #[cfg(feature = "mcp")]
        let mcp = {
            let mcp = if self
                .hooks
                .iter()
                .any(|hook| matches!(hook, Hook::OnMcpCall(_)))
            {
                tool.as_deref().and_then(crate::mcp::Invocation::from_tool)
            } else {
                None
            };
            if let Some(invocation) = mcp {
                if !execution.mcp_feedback.contains_key(key)
                    && let Some(feedback) = context.has_received_feedback(call).await
                {
                    execution.mcp_feedback.insert(key.clone(), feedback);
                }
                let feedback = execution.mcp_feedback.get(key);
                let mut output = None;
                if matches!(feedback, Some(ToolFeedback::Refused { .. })) {
                    output = Some(ToolOutput::text("MCP call refused"));
                } else {
                    invoke_hooks!(
                        OnMcpCall, self, call, invocation.before(feedback, &mut output);
                        on_error { output = Some(ToolOutput::fail("MCP call blocked by hook")); }
                        ; until output.is_some()
                    );
                }
                let feedback = execution.mcp_feedback.remove(key);
                if let Some(output) = output {
                    execution.tools.insert(
                        key.clone(),
                        DispatchedTool::Finished(ToolResult {
                            requested_feedback: output.is_feedback_required(),
                            output: Ok(output),
                            span: tracing::Span::current(),
                            next_hook: 0,
                            mcp: None,
                            next_mcp_hook: 0,
                        }),
                    );
                    return;
                }
                Some(invocation.prepare(feedback.as_ref()))
            } else {
                None
            }
        };
        execution.dispatch(
            key,
            tool,
            context,
            #[cfg(feature = "mcp")]
            mcp,
        );
    }

    /// Hooks need the live agent. Keep that dependency here, outside the batch.
    pub(crate) async fn run_tools<'a>(
        &mut self,
        calls: &'a [ToolCall],
    ) -> Result<Vec<&'a ToolCall>, AgentError> {
        tracing::debug!(count = calls.len(), "Executing tool calls");
        // Hooks can mutate the agent. Keep execution separate while they run
        // and return unfinished work to this instance even on cancellation.
        let execution = std::mem::take(&mut self.execution);
        let mut guard = scopeguard::guard((self, execution), |(agent, mut execution)| {
            if !execution.tools.is_empty()
                && let Some(reason) = agent.stop_reason()
            {
                // The stop wins over earlier failures. Approval may resume the
                // batch, and failures of the newly approved action still count.
                execution.terminal_error = None;
                execution.stopped = !reason.is_feedback_required();
            }
            agent.execution = execution;
        });
        let (agent, execution) = &mut *guard;
        let keys: Vec<_> = calls
            .iter()
            .map(|call| ExecutionKey(Arc::new(call.clone())))
            .collect();
        for (call, key) in calls.iter().zip(&keys) {
            if execution.needs_dispatch(key) {
                agent.dispatch_tool(execution, key, call).await;
            }
        }

        let mut feedback = Vec::new();
        for (call, key) in calls.iter().zip(keys) {
            let result = execution.join(&key).await?;
            #[cfg(feature = "mcp")]
            if let Some(invocation) = &result.mcp
                && !result.requested_feedback
            {
                invoke_hooks!(
                    OnMcpCall from result.next_mcp_hook, *agent, call, invocation.after(&mut result.output);
                    on_error {
                        result.output = Ok(ToolOutput::fail("MCP result blocked by hook"));
                        break;
                    }
                );
                result.mcp = None;
            }
            invoke_hooks!(AfterTool from result.next_hook, *agent, call, &mut result.output);
            let (output, failure) = result.message(call, agent.context()).await;
            let awaiting_feedback = output.is_feedback_required() && !result.requested_feedback;
            if let Some(error) = failure {
                execution.failed(call, error, agent.tool_retry_limit);
            }
            if let Some(reason) = stop_reason(call, &output) {
                agent.stop(reason).await;
            }
            if output.is_feedback_required() {
                feedback.push(call);
                if awaiting_feedback {
                    continue;
                }
            } else {
                agent
                    .add_message(ChatMessage::ToolOutput(call.clone(), output))
                    .await?;
            }
            execution.tools.remove(&key);
        }

        if !agent.is_stopped()
            && let Some((call, _)) = execution.terminal_error.as_deref()
        {
            agent
                .stop(StopReason::ToolCallsOverLimit(call.clone()))
                .await;
            if let Some(failure) = execution.terminal_error.take() {
                return Err(failure.1.into());
            }
        }
        execution.reset_batch();
        Ok(feedback)
    }
}

enum DispatchedTool {
    Running(tokio::task::JoinHandle<ToolResult>),
    Finished(ToolResult),
}

struct ToolResult {
    span: tracing::Span,
    output: Result<ToolOutput, ToolError>,
    next_hook: usize,
    #[cfg(feature = "mcp")]
    mcp: Option<crate::mcp::Invocation>,
    #[cfg(feature = "mcp")]
    next_mcp_hook: usize,
    requested_feedback: bool,
}

impl ToolResult {
    async fn message(
        &mut self,
        call: &ToolCall,
        context: &dyn AgentContext,
    ) -> (ToolOutput, Option<ToolError>) {
        // A hook can ask for feedback after the action has already happened.
        // Never repeat the action or reveal the output the hook replaced.
        if !self.requested_feedback
            && matches!(self.output, Ok(ToolOutput::FeedbackRequired(_)))
            && let Some(feedback) = context.has_received_feedback(call).await
        {
            self.output = Ok(ToolOutput::text(match feedback {
                ToolFeedback::Approved { .. } => "Feedback approved for completed tool call",
                ToolFeedback::Refused { .. } => "Feedback refused for completed tool call",
            }));
        }

        // Count a failure before awaiting history. Cache its message so a
        // cancelled write can be retried without counting the error twice.
        let (message, failure) = match &self.output {
            Ok(output) => (output.clone(), None),
            Err(error) => {
                let message = ToolOutput::fail(error.to_string());
                let failure = std::mem::replace(&mut self.output, Ok(message.clone())).err();
                (message, failure)
            }
        };
        self.span.in_scope(|| trace_tool_output(call, &message));
        (message, failure)
    }
}

impl ToolExecution {
    fn reset_batch(&mut self) {
        #[cfg(feature = "mcp")]
        self.mcp_feedback.clear();
        self.stopped = false;
        self.terminal_error = None;
    }

    async fn join(&mut self, call: &ExecutionKey) -> Result<&mut ToolResult, AgentError> {
        if let Some(task) = self.tools.get_mut(call)
            && let DispatchedTool::Running(handle) = task
        {
            match handle.await {
                Ok(result) => *task = DispatchedTool::Finished(result),
                Err(err) => {
                    self.tools.remove(call);
                    return Err(AgentError::ToolFailedToJoin(call.0.name().to_owned(), err));
                }
            }
        }
        match self.tools.get_mut(call) {
            Some(DispatchedTool::Finished(result)) => Ok(result),
            _ => Err(AgentError::UnfulfilledToolCalls),
        }
    }

    fn failed(&mut self, call: &ToolCall, error: ToolError, limit: usize) {
        if self.over_limit(call, limit) {
            tracing::error!(?error, "Tool call failed, retry limit reached: {error}");
            self.terminal_error
                .get_or_insert_with(|| Box::new((call.clone(), error)));
        } else {
            tracing::warn!(
                ?error,
                tool_name = call.name(),
                "Tool call failed, retrying"
            );
        }
    }

    fn over_limit(&mut self, tool_call: &ToolCall, limit: usize) -> bool {
        let mut s = DefaultHasher::new();
        tool_call.hash(&mut s);
        let hash = s.finish();

        let retries = self.retries.entry(hash).or_default();
        let over_limit = *retries >= limit;
        *retries += 1;
        over_limit
    }

    fn reconcile(&mut self, history: &[ChatMessage], pending: &[ToolCall]) {
        #[cfg(feature = "mcp")]
        self.mcp_feedback
            .retain(|key, _| pending.contains(key.0.as_ref()));
        if self.tools.is_empty() {
            return;
        }
        // A backend may save the last output before its write future returns.
        // Retire that task, but still deliver this batch's stop or error.
        let open: HashSet<_> = pending.iter().map(|call| (call.id(), call)).collect();
        let recorded: HashSet<_> = history
            .iter()
            .rev()
            .take_while(|message| !matches!(message, ChatMessage::Assistant(..)))
            .filter_map(|message| match message {
                ChatMessage::ToolOutput(call, _) => Some((call.id(), call)),
                _ => None,
            })
            .collect();
        let mut saved = false;
        self.tools.retain(|key, _| {
            let call = (key.0.id(), key.0.as_ref());
            saved |= recorded.contains(&call);
            open.contains(&call)
        });
        if self.tools.is_empty() && !saved {
            self.reset_batch();
        }
    }

    // A hook can turn an already completed action into a feedback request.
    // Only the tool itself can tell us it paused before acting.
    fn needs_dispatch(&self, call: &ExecutionKey) -> bool {
        matches!(
            self.tools.get(call),
            None | Some(DispatchedTool::Finished(ToolResult {
                requested_feedback: true,
                output: Ok(ToolOutput::FeedbackRequired(_)),
                ..
            }))
        )
    }

    fn dispatch(
        &mut self,
        key: &ExecutionKey,
        tool: Option<Box<dyn Tool>>,
        context: Arc<dyn AgentContext>,
        #[cfg(feature = "mcp")] mcp: Option<crate::mcp::Invocation>,
    ) {
        let tool_call = Arc::clone(&key.0);
        if tool.is_some() {
            tracing::info!("Calling tool `{}`", tool_call.name());
        } else {
            tracing::warn!("Tool {} not found", tool_call.name());
        }

        let tool_span =
            tracing::info_span!("tool", "otel.name" = format!("tool.{}", tool_call.name()),)
                .or_current();

        let span = tool_span.clone();
        let handle = tokio::spawn(
            async move {
                let output = match tool {
                    Some(tool) => tool.invoke(&*context, &tool_call).await,
                    None => Err(ToolError::unknown(anyhow::anyhow!(
                        "Unknown tool '{}'. Use an available tool.",
                        tool_call.name()
                    ))),
                };
                ToolResult {
                    requested_feedback: matches!(output, Ok(ToolOutput::FeedbackRequired(_))),
                    output,
                    span,
                    next_hook: 0,
                    #[cfg(feature = "mcp")]
                    mcp,
                    #[cfg(feature = "mcp")]
                    next_mcp_hook: 0,
                }
            }
            .instrument(tool_span),
        );

        self.tools
            .insert(key.clone(), DispatchedTool::Running(handle));
    }
}

fn stop_reason(call: &ToolCall, output: &ToolOutput) -> Option<StopReason> {
    match output {
        ToolOutput::Stop(message) => {
            Some(StopReason::RequestedByTool(call.clone(), message.clone()))
        }
        ToolOutput::FeedbackRequired(payload) => Some(StopReason::FeedbackRequired {
            tool_call: call.clone(),
            payload: payload.clone(),
        }),
        ToolOutput::AgentFailed(message) => Some(StopReason::AgentFailed(message.clone())),
        _ => None,
    }
}

/// Returns unanswered calls from the latest assistant message, in their original order.
/// Only results after that message with matching call IDs count as answers.
fn pending_tool_calls(messages: &[ChatMessage]) -> Vec<ToolCall> {
    let mut completed = HashSet::new();
    for message in messages.iter().rev() {
        match message {
            ChatMessage::ToolOutput(call, _) => {
                completed.insert(call.id());
            }
            ChatMessage::Assistant(_, tool_calls) => {
                return tool_calls
                    .iter()
                    .flatten()
                    .filter(|call| !completed.contains(call.id()))
                    .cloned()
                    .collect();
            }
            _ => (),
        }
    }

    Vec::new()
}

/// Records the tool output that ends up in the history, i.e. after `AfterTool` hooks have run.
///
/// Hooks can truncate or summarize large outputs; recording the raw output would make tracing
/// layers copy it regardless.
fn trace_tool_output(tool_call: &ToolCall, output: &ToolOutput) {
    if cfg!(feature = "langfuse") {
        debug!(
            langfuse.output = %output,
            langfuse.input = tool_call.args(),
            tool_name = tool_call.name(),
        );
    } else {
        debug!(
            output = %output,
            tool_name = tool_call.name(),
            "Completed tool call"
        );
    }
}

#[cfg(test)]
mod resume_tests;
#[cfg(test)]
mod unknown_tool_tests;
