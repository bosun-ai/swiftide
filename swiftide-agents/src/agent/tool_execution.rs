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
    batch: ToolBatch,
}

/// The loop decides whether a queued user message can start a new turn.
pub(super) enum Resume {
    Ready,
    Stopped,
    AwaitingFeedback,
}

/// Recover the previous turn before the loop starts.
pub(super) async fn resume(agent: &mut Agent) -> Result<Resume, AgentError> {
    let pending = pending_tool_calls(&agent.history().await?);
    agent.execution.batch.reconcile(&pending);
    if pending.is_empty() {
        return Ok(Resume::Ready);
    }

    // Keep an earlier sibling's stop. Otherwise run the pending calls with
    // normal stop semantics, restoring the old state on cancellation.
    let previous = (!agent.execution.batch.stopped)
        .then(|| std::mem::replace(&mut agent.state, State::Running));
    let mut agent = scopeguard::guard(agent, |agent| {
        if agent.is_running()
            && let Some(previous) = previous
        {
            agent.state = previous;
        }
    });

    let feedback = execute(&mut agent, &pending).await?;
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
pub(super) async fn run_pending(
    agent: &mut Agent,
    messages: &[ChatMessage],
) -> Result<bool, AgentError> {
    let calls = pending_tool_calls(messages);
    if calls.is_empty() {
        return Ok(false);
    }
    run(agent, &calls).await?;
    Ok(true)
}

pub(super) async fn run(agent: &mut Agent, calls: &[ToolCall]) -> Result<(), AgentError> {
    execute(agent, calls).await?;
    Ok(())
}

/// Return the calls left open for feedback.
async fn execute<'a>(
    agent: &mut Agent,
    tool_calls: &'a [ToolCall],
) -> Result<Vec<&'a ToolCall>, AgentError> {
    tracing::debug!("LLM returned tool calls: {:?}", tool_calls);

    // Hooks need mutable access to the agent. Give the batch back to the
    // agent on cancellation, including tasks whose results are being saved.
    let batch = std::mem::take(&mut agent.execution.batch);
    let mut guard = scopeguard::guard((agent, batch), |(agent, mut batch)| {
        if !batch.tools.is_empty() {
            batch.stopped = agent
                .stop_reason()
                .is_some_and(|reason| !reason.is_feedback_required());
            agent.execution.batch = batch;
        }
    });
    let (agent, batch) = &mut *guard;
    batch.run(agent, tool_calls).await
}

impl ToolExecution {
    fn over_limit(&mut self, tool_call: &ToolCall, limit: usize) -> bool {
        let mut s = DefaultHasher::new();
        tool_call.hash(&mut s);
        let hash = s.finish();

        let retries = self.retries.entry(hash).or_default();
        let over_limit = *retries >= limit;
        *retries += 1;
        over_limit
    }
}

#[derive(Default)]
struct ToolBatch {
    tools: HashMap<Arc<ToolCall>, DispatchedTool>,
    stopped: bool,
    terminal_error: Option<Box<(ToolCall, ToolError)>>,
}

struct DispatchedTool {
    handle: tokio::task::JoinHandle<Result<ToolOutput, ToolError>>,
    span: tracing::Span,
    output: Option<Result<ToolOutput, ToolError>>,
    next_hook: usize,
}

impl DispatchedTool {
    // Replace a feedback request only when its new dispatch succeeds. The
    // rest of the batch, including any earlier stop, survives approval.
    fn needs_approval(&self) -> bool {
        matches!(self.output, Some(Ok(ToolOutput::FeedbackRequired(_))))
    }

    async fn start(agent: &mut Agent, tool_call: Arc<ToolCall>) -> Self {
        let tool = agent
            .tools()
            .iter()
            .find(|t| t.name() == tool_call.name())
            .cloned();
        if tool.is_some() {
            tracing::info!("Calling tool `{}`", tool_call.name());
        } else {
            tracing::warn!("Tool {} not found", tool_call.name());
        }

        let context: Arc<dyn AgentContext> = Arc::clone(&agent.context);

        invoke_hooks!(BeforeTool, agent, &tool_call);

        let tool_span =
            tracing::info_span!("tool", "otel.name" = format!("tool.{}", tool_call.name()),)
                .or_current();

        let handle = tokio::spawn(
            async move {
                match tool {
                    Some(tool) => tool.invoke(&*context, &tool_call).await,
                    None => Err(ToolError::unknown(anyhow::anyhow!(
                        "Unknown tool '{}'. Use an available tool.",
                        tool_call.name()
                    ))),
                }
            }
            .instrument(tool_span.clone()),
        );

        Self {
            handle,
            span: tool_span,
            output: None,
            next_hook: 0,
        }
    }

    async fn finish(
        &mut self,
        agent: &mut Agent,
        call: &ToolCall,
    ) -> Result<ToolOutput, tokio::task::JoinError> {
        let output = match &mut self.output {
            Some(output) => output,
            slot @ None => slot.insert((&mut self.handle).await?),
        };
        invoke_hooks!(AfterTool from self.next_hook, agent, call, &mut *output);
        // Keep the original result until the history write succeeds.
        let message = match output {
            Ok(output) => output.clone(),
            Err(error) => ToolOutput::fail(error.to_string()),
        };
        self.span.in_scope(|| trace_tool_output(call, &message));
        Ok(message)
    }
}

impl ToolBatch {
    fn reconcile(&mut self, pending: &[ToolCall]) {
        if self.tools.is_empty() {
            return;
        }
        let open: HashSet<_> = pending.iter().collect();
        self.tools.retain(|call, _| open.contains(call.as_ref()));
        if self.tools.is_empty() {
            *self = Self::default();
        }
    }

    async fn run<'a>(
        &mut self,
        agent: &mut Agent,
        tool_calls: &'a [ToolCall],
    ) -> Result<Vec<&'a ToolCall>, AgentError> {
        for call in tool_calls {
            if self
                .tools
                .get(call)
                .is_none_or(DispatchedTool::needs_approval)
            {
                let call = Arc::new(call.clone());
                let task = DispatchedTool::start(agent, Arc::clone(&call)).await;
                self.tools.insert(call, task);
            }
        }

        // Dispatch in parallel, then commit results in the assistant's order.
        let mut feedback_calls = Vec::new();
        let mut control_stop = self.stopped;
        for call in tool_calls {
            let task = self
                .tools
                .get_mut(call)
                .ok_or(AgentError::UnfulfilledToolCalls)?;
            let output = match task.finish(agent, call).await {
                Ok(output) => output,
                Err(err) => {
                    self.tools.remove(call);
                    return Err(AgentError::ToolFailedToJoin(call.name().to_owned(), err));
                }
            };
            if let Some(reason) = stop_reason(call, &output) {
                control_stop = true;
                agent.stop(reason).await;
            }
            if output.is_feedback_required() {
                feedback_calls.push(call);
            } else {
                agent
                    .add_message(ChatMessage::ToolOutput(call.clone(), output))
                    .await?;
            }

            // Count a failure once, after it has been recorded. Finish the batch
            // before surfacing the first terminal error.
            if let Some(Err(error)) = task.output.take() {
                if agent.execution.over_limit(call, agent.tool_retry_limit) {
                    tracing::error!(?error, "Tool call failed, retry limit reached: {error}");
                    self.terminal_error
                        .get_or_insert_with(|| Box::new((call.clone(), error)));
                } else {
                    tracing::warn!(?error, tool_call = ?call, "Tool call failed, retrying");
                }
            }
            self.tools.remove(call);
        }

        if let Some(failure) = self.terminal_error.take()
            && !control_stop
        {
            let (call, error) = *failure;
            agent.stop(StopReason::ToolCallsOverLimit(call)).await;
            return Err(error.into());
        }
        Ok(feedback_calls)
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
