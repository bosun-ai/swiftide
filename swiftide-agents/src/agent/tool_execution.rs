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
    AgentContext,
    chat_completion::{ChatMessage, Tool, ToolCall, ToolOutput, errors::ToolError},
};
use tracing::{Instrument, debug};

#[derive(Default)]
pub(super) struct ToolExecution {
    retries: HashMap<u64, usize>,
    tools: HashMap<Arc<ToolCall>, DispatchedTool>,
    stopped: bool,
    terminal_error: Option<Box<(ToolCall, ToolError)>>,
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
        let pending = pending_tool_calls(&self.history().await?);
        self.execution.reconcile(&pending);
        if pending.is_empty() {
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
        if agent
            .stop_reason()
            .is_some_and(StopReason::is_feedback_required)
            && remaining.iter().eq(feedback)
        {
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

    /// Hooks need the live agent. Keep that dependency here, outside the batch.
    pub(super) async fn run_tools<'a>(
        &mut self,
        calls: &'a [ToolCall],
    ) -> Result<Vec<&'a ToolCall>, AgentError> {
        tracing::debug!(?calls, "LLM returned tool calls");
        // Hooks can mutate the agent. Keep execution separate while they run
        // and return unfinished work to this instance even on cancellation.
        let execution = std::mem::take(&mut self.execution);
        let mut guard = scopeguard::guard((self, execution), |(agent, mut execution)| {
            execution.interrupted(agent.stop_reason());
            agent.execution = execution;
        });
        let (agent, execution) = &mut *guard;
        for call in calls {
            if execution.needs_dispatch(call) {
                let tool = agent
                    .tools()
                    .iter()
                    .find(|t| t.name() == call.name())
                    .cloned();
                let context = Arc::clone(&agent.context);
                invoke_hooks!(BeforeTool, *agent, call);
                execution.dispatch(call, tool, context);
            }
        }

        let mut feedback = Vec::new();
        let mut control_stop = execution.stopped;
        for call in calls {
            let result = execution.join(call).await?;
            invoke_hooks!(AfterTool from result.next_hook, *agent, call, &mut result.output);
            let output = result.message(call);
            if let Some(reason) = stop_reason(call, &output) {
                control_stop = true;
                agent.stop(reason).await;
            }
            if output.is_feedback_required() {
                feedback.push(call);
            } else {
                agent
                    .add_message(ChatMessage::ToolOutput(call.clone(), output))
                    .await?;
            }
            execution.recorded(call, agent.tool_retry_limit);
        }

        if let Some((call, error)) = execution.finish(control_stop) {
            agent.stop(StopReason::ToolCallsOverLimit(call)).await;
            return Err(error.into());
        }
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
}

impl ToolResult {
    fn message(&self, call: &ToolCall) -> ToolOutput {
        // Keep the original result until the history write succeeds.
        let message = match &self.output {
            Ok(output) => output.clone(),
            Err(error) => ToolOutput::fail(error.to_string()),
        };
        self.span.in_scope(|| trace_tool_output(call, &message));
        message
    }
}

impl ToolExecution {
    fn interrupted(&mut self, reason: Option<&StopReason>) {
        self.stopped = !self.tools.is_empty() && reason.is_some_and(|r| !r.is_feedback_required());
        if self.tools.is_empty() {
            self.terminal_error = None;
        }
    }

    async fn join(&mut self, call: &ToolCall) -> Result<&mut ToolResult, AgentError> {
        if let Some(task) = self.tools.get_mut(call)
            && let DispatchedTool::Running(handle) = task
        {
            match handle.await {
                Ok(result) => *task = DispatchedTool::Finished(result),
                Err(err) => {
                    self.tools.remove(call);
                    return Err(AgentError::ToolFailedToJoin(call.name().to_owned(), err));
                }
            }
        }
        match self.tools.get_mut(call) {
            Some(DispatchedTool::Finished(result)) => Ok(result),
            _ => Err(AgentError::UnfulfilledToolCalls),
        }
    }

    // Count failures only once their history write succeeds.
    fn recorded(&mut self, call: &ToolCall, limit: usize) {
        let Some(DispatchedTool::Finished(ToolResult {
            output: Err(error), ..
        })) = self.tools.remove(call)
        else {
            return;
        };
        if self.over_limit(call, limit) {
            tracing::error!(?error, "Tool call failed, retry limit reached: {error}");
            self.terminal_error
                .get_or_insert_with(|| Box::new((call.clone(), error)));
        } else {
            tracing::warn!(?error, tool_call = ?call, "Tool call failed, retrying");
        }
    }

    fn finish(&mut self, control_stop: bool) -> Option<(ToolCall, ToolError)> {
        self.terminal_error
            .take()
            .filter(|_| !control_stop)
            .map(|failure| *failure)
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

    fn reconcile(&mut self, pending: &[ToolCall]) {
        if self.tools.is_empty() {
            return;
        }
        let open: HashSet<_> = pending.iter().collect();
        self.tools.retain(|call, _| open.contains(call.as_ref()));
        if self.tools.is_empty() {
            self.stopped = false;
            self.terminal_error = None;
        }
    }

    fn needs_dispatch(&self, call: &ToolCall) -> bool {
        matches!(
            self.tools.get(call),
            None | Some(DispatchedTool::Finished(ToolResult {
                output: Ok(ToolOutput::FeedbackRequired(_)),
                ..
            }))
        )
    }

    fn dispatch(
        &mut self,
        call: &ToolCall,
        tool: Option<Box<dyn Tool>>,
        context: Arc<dyn AgentContext>,
    ) {
        let key = Arc::new(call.clone());
        let tool_call = Arc::clone(&key);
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
                    output,
                    span,
                    next_hook: 0,
                }
            }
            .instrument(tool_span),
        );

        self.tools.insert(key, DispatchedTool::Running(handle));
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
            args = ?tool_call.args(),
            tool_name = tool_call.name(),
            "Completed tool call"
        );
    }
}

#[cfg(test)]
mod resume_tests;
#[cfg(test)]
mod unknown_tool_tests;
