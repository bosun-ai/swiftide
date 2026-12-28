#![allow(dead_code)]
use crate::{
    default_context::DefaultContext,
    duplicate_tools::{DuplicateTools, Resolution},
    errors::AgentError,
    hooks::{
        AfterCompletionFn, AfterEachFn, AfterToolFn, BeforeAllFn, BeforeCompletionFn, BeforeToolFn,
        Hook, HookTypes, MessageHookFn, OnStartFn, OnStopFn, OnStreamFn,
    },
    invoke_hooks,
    state::{self, StopReason},
    tools::{arg_preprocessor::ArgPreprocessor, control::Stop},
};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    hash::{DefaultHasher, Hash as _, Hasher as _},
    sync::Arc,
};

use derive_builder::Builder;
use futures_util::stream::StreamExt;
use swiftide_core::{
    AgentContext, ToolBox,
    chat_completion::{
        ChatCompletion, ChatCompletionRequest, ChatMessage, Tool, ToolCall, ToolOutput,
        errors::ToolError,
    },
    prompt::Prompt,
};
use tracing::{Instrument, debug};

/// Agents are the main interface for building agentic systems.
///
/// Construct agents by calling the builder, setting an llm, configure hooks, tools and other
/// customizations.
///
/// # Important defaults
///
/// - The default context is the `DefaultContext`, executing tools locally with the `LocalExecutor`.
/// - A default `stop` tool is provided for agents to explicitly stop if needed
/// - No system prompt is configured by default.
///
///   Agents are *not* cheap to clone. However, if an agent gets cloned, it will operate on the
///   same context.
#[derive(Builder)]
pub struct Agent {
    /// Hooks are functions that are called at specific points in the agent's lifecycle.
    #[builder(default, setter(custom))]
    pub(crate) hooks: Arc<Vec<Hook>>,
    /// The context in which the agent operates, by default this is the `DefaultContext`.
    #[builder(
        setter(custom),
        default = Arc::new(DefaultContext::default()) as Arc<dyn AgentContext>
    )]
    pub(crate) context: Arc<dyn AgentContext>,
    /// Tools the agent can use
    #[builder(default = Agent::default_tools(), setter(custom))]
    pub(crate) tools: HashSet<Box<dyn Tool>>,

    /// Toolboxes are collections of tools that can be added to the agent.
    ///
    /// Toolboxes make their tools available to the agent at runtime.
    #[builder(default)]
    pub(crate) toolboxes: Vec<Box<dyn ToolBox>>,

    /// What the agent does when two of its toolboxes provide a tool with the same name. By
    /// default, the tool from the first toolbox is kept and the others are logged and skipped.
    #[builder(default)]
    pub(crate) on_duplicate_tools: DuplicateTools,

    /// The language model that the agent uses for completion.
    #[builder(setter(custom))]
    pub(crate) llm: Box<dyn ChatCompletion>,

    /// System prompt for the agent when it starts
    ///
    /// Some agents profit significantly from a tailored prompt. But it is not always needed.
    ///
    /// Anything that converts into a [`Prompt`] can be provided.
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use swiftide_agents::Agent;
    /// Agent::builder()
    ///     .system_prompt("You are an expert engineer")
    ///     .build().unwrap();
    /// ```
    #[builder(setter(into, strip_option), default)]
    pub(crate) system_prompt: Option<Prompt>,

    /// Initial state of the agent
    #[builder(private, default = state::State::default())]
    pub(crate) state: state::State,

    /// Optional limit on the amount of loops the agent can run.
    /// The counter is reset when the agent is stopped.
    #[builder(default, setter(strip_option))]
    pub(crate) limit: Option<usize>,

    /// The maximum amount of times the failed output of a tool will be send
    /// to an LLM before the agent stops. Defaults to 3.
    ///
    /// LLMs sometimes send missing arguments, or a tool might actually fail, but retrying could be
    /// worth while. If the limit is not reached, the agent will send the formatted error back to
    /// the LLM.
    ///
    /// The limit is hashed based on the tool call name and arguments, so the limit is per tool
    /// call, including unavailable tools. Call IDs do not affect the limit. A limit of zero stops
    /// after the first failure.
    ///
    /// This limit is _not_ reset when the agent is stopped.
    #[builder(default = 3)]
    pub(crate) tool_retry_limit: usize,

    /// Enables streaming the chat completion responses for the agent.
    #[builder(default)]
    pub(crate) streaming: bool,

    /// When set to true, any tools in `Agent::default_tools` will be omitted. Only works if you
    /// at at least one tool of your own.
    #[builder(private, default)]
    pub(crate) clear_default_tools: bool,

    /// Internally tracks the amount of times a tool has been retried. The key is a hash based on
    /// the name and args of the tool.
    #[builder(private, default)]
    pub(crate) tool_retries_counter: HashMap<u64, usize>,

    /// The name of the agent; optional
    #[builder(default = "unnamed_agent".into(), setter(into))]
    pub(crate) name: String,

    /// User messages waiting for any pending tool calls to complete.
    #[builder(private, default)]
    pub(crate) pending_user_messages: VecDeque<String>,

    /// A dropped run can leave spawned tools running or waiting for their output to be saved.
    #[builder(setter(skip))]
    interrupted: InterruptedBatch,
}

#[derive(Default)]
struct InterruptedBatch {
    tools: HashMap<ToolCall, DispatchedTool>,
    stopped: bool,
    terminal_error: Option<Box<(ToolCall, ToolError)>>,
}

struct DispatchedTool {
    handle: tokio::task::JoinHandle<Result<ToolOutput, ToolError>>,
    span: tracing::Span,
    output: Option<Result<ToolOutput, ToolError>>,
    after_tool_done: bool,
}

impl DispatchedTool {
    async fn finish(
        &mut self,
        agent: &mut Agent,
        call: &ToolCall,
    ) -> Result<&Result<ToolOutput, ToolError>, tokio::task::JoinError> {
        let output = match &mut self.output {
            Some(output) => output,
            slot @ None => slot.insert((&mut self.handle).await?),
        };
        if !self.after_tool_done {
            invoke_hooks!(AfterTool, agent, call, &mut *output);
            self.after_tool_done = true;
        }
        Ok(output)
    }
}

impl Clone for Agent {
    fn clone(&self) -> Self {
        Agent {
            hooks: self.hooks.clone(),
            context: Arc::new(self.context.clone()),
            tools: self.tools.clone(),
            toolboxes: self.toolboxes.clone(),
            on_duplicate_tools: self.on_duplicate_tools,
            llm: self.llm.clone(),
            system_prompt: self.system_prompt.clone(),
            state: self.state.clone(),
            limit: self.limit,
            tool_retry_limit: self.tool_retry_limit,
            tool_retries_counter: HashMap::new(),
            streaming: self.streaming,
            name: self.name.clone(),
            clear_default_tools: self.clear_default_tools,
            pending_user_messages: VecDeque::new(),
            interrupted: InterruptedBatch::default(),
        }
    }
}

impl std::fmt::Debug for Agent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Agent")
            .field("name", &self.name)
            // display hooks as a list of type: number of hooks
            .field(
                "hooks",
                &self
                    .hooks
                    .iter()
                    .map(std::string::ToString::to_string)
                    .collect::<Vec<_>>(),
            )
            .field(
                "tools",
                &self
                    .tools
                    .iter()
                    .map(swiftide_core::Tool::name)
                    .collect::<Vec<_>>(),
            )
            .field("llm", &"Box<dyn ChatCompletion>")
            .field("state", &self.state)
            .finish()
    }
}

impl AgentBuilder {
    /// The context in which the agent operates, by default this is the `DefaultContext`.
    pub fn context(&mut self, context: impl AgentContext + 'static) -> &mut AgentBuilder
    where
        Self: Clone,
    {
        self.context = Some(Arc::new(context) as Arc<dyn AgentContext>);
        self
    }

    /// Returns a mutable reference to the system prompt, if it is set.
    pub fn system_prompt_mut(&mut self) -> Option<&mut Prompt> {
        self.system_prompt.as_mut().and_then(Option::as_mut)
    }

    /// Disable the system prompt.
    pub fn no_system_prompt(&mut self) -> &mut Self {
        self.system_prompt = Some(None);

        self
    }

    /// Add a hook to the agent.
    pub fn add_hook(&mut self, hook: Hook) -> &mut Self {
        let hooks = self.hooks.get_or_insert_with(Arc::default);
        Arc::make_mut(hooks).push(hook);

        self
    }

    /// Set the hooks for the agent.
    pub fn hooks(&mut self, hooks: impl Into<Vec<Hook>>) -> &mut Self {
        self.hooks = Some(Arc::new(hooks.into()));
        self
    }

    /// Adds a tool to the agent
    pub fn add_tool(&mut self, tool: impl Tool + 'static) -> &mut Self {
        let tools = self.tools.get_or_insert_with(HashSet::new);
        if let Some(tool) = tools.replace(tool.boxed()) {
            tracing::debug!("Tool {} already exists, replacing", tool.name());
        }

        self
    }

    /// Add a hook that runs once, before all completions. Even if the agent is paused and resumed,
    /// before all will not trigger again.
    pub fn before_all(&mut self, hook: impl BeforeAllFn + 'static) -> &mut Self {
        self.add_hook(Hook::BeforeAll(Box::new(hook)))
    }

    /// Add a hook that runs once, when the agent starts. This hook also runs if the agent stopped
    /// and then starts again. The hook runs after any `before_all` hooks and before the
    /// `before_completion` hooks.
    pub fn on_start(&mut self, hook: impl OnStartFn + 'static) -> &mut Self {
        self.add_hook(Hook::OnStart(Box::new(hook)))
    }

    /// Add a hook that runs when the agent receives a streaming response
    ///
    /// The response will always include both the current accumulated message and the delta
    ///
    /// This will set `self.streaming` to true, there is no need to set it manually for the default
    /// behaviour.
    pub fn on_stream(&mut self, hook: impl OnStreamFn + 'static) -> &mut Self {
        self.streaming = Some(true);
        self.add_hook(Hook::OnStream(Box::new(hook)))
    }

    /// Add a hook that runs before each completion.
    pub fn before_completion(&mut self, hook: impl BeforeCompletionFn + 'static) -> &mut Self {
        self.add_hook(Hook::BeforeCompletion(Box::new(hook)))
    }

    /// Add a hook that runs after each tool. The `Result<ToolOutput, ToolError>` is provided
    /// as mut, so the tool output can be fully modified.
    ///
    /// The `ToolOutput` also references the original `ToolCall`, allowing you to match at runtime
    /// what tool to interact with.
    pub fn after_tool(&mut self, hook: impl AfterToolFn + 'static) -> &mut Self {
        self.add_hook(Hook::AfterTool(Box::new(hook)))
    }

    /// Add a hook that runs before each tool. Yields an immutable reference to the `ToolCall`.
    pub fn before_tool(&mut self, hook: impl BeforeToolFn + 'static) -> &mut Self {
        self.add_hook(Hook::BeforeTool(Box::new(hook)))
    }

    /// Add a hook that runs after each completion, before tool invocation and/or new messages.
    pub fn after_completion(&mut self, hook: impl AfterCompletionFn + 'static) -> &mut Self {
        self.add_hook(Hook::AfterCompletion(Box::new(hook)))
    }

    /// Add a hook that runs after each completion, after tool invocations, right before a new loop
    /// might start
    pub fn after_each(&mut self, hook: impl AfterEachFn + 'static) -> &mut Self {
        self.add_hook(Hook::AfterEach(Box::new(hook)))
    }

    /// Add a hook that runs when a new message is added to the context. Note that each tool adds a
    /// separate message.
    pub fn on_new_message(&mut self, hook: impl MessageHookFn + 'static) -> &mut Self {
        self.add_hook(Hook::OnNewMessage(Box::new(hook)))
    }

    pub fn on_stop(&mut self, hook: impl OnStopFn + 'static) -> &mut Self {
        self.add_hook(Hook::OnStop(Box::new(hook)))
    }

    /// Set the LLM for the agent. An LLM must implement the `ChatCompletion` trait.
    pub fn llm<LLM: ChatCompletion + Clone + 'static>(&mut self, llm: &LLM) -> &mut Self {
        let boxed: Box<dyn ChatCompletion> = Box::new(llm.clone()) as Box<dyn ChatCompletion>;

        self.llm = Some(boxed);
        self
    }

    /// Removes the default `stop` tool from the agent. This allows you to add your own or use
    /// other methods to stop the agent.
    ///
    /// Note that you can also just override the tool if the name of the tool is `stop`.
    pub fn without_default_stop_tool(&mut self) -> &mut Self {
        self.clear_default_tools = Some(true);
        self
    }

    fn builder_default_tools(&self) -> HashSet<Box<dyn Tool>> {
        if self.clear_default_tools.is_some_and(|b| b) {
            HashSet::new()
        } else {
            Agent::default_tools()
        }
    }

    /// Define the available tools for the agent. Tools must implement the `Tool` trait.
    ///
    /// See the `swiftide_macros::tool` attribute macro and the `swiftide_macros::Tool` derive
    /// macro for easy ways to create (many) tools.
    pub fn tools<TOOL, I: IntoIterator<Item = TOOL>>(&mut self, tools: I) -> &mut Self
    where
        TOOL: Into<Box<dyn Tool>>,
    {
        self.tools = Some(
            self.builder_default_tools()
                .into_iter()
                .chain(tools.into_iter().map(Into::into))
                .collect(),
        );
        self
    }

    /// Add a toolbox to the agent. Toolboxes are collections of tools that can be added
    /// to the agent. Available tools are discovered at runtime, every time the agent starts.
    ///
    /// Agents can have many toolboxes.
    pub fn add_toolbox(&mut self, toolbox: impl ToolBox + 'static) -> &mut Self {
        let toolboxes = self.toolboxes.get_or_insert_with(Vec::new);
        toolboxes.push(Box::new(toolbox));

        self
    }
}

impl Agent {
    /// Build a new agent
    pub fn builder() -> AgentBuilder {
        AgentBuilder::default()
            .tools(Agent::default_tools())
            .to_owned()
    }

    /// The name of the agent
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Default tools for the agent that it always includes
    /// Right now this is the `stop` tool, which allows the agent to stop itself.
    pub fn default_tools() -> HashSet<Box<dyn Tool>> {
        HashSet::from([Stop::default().boxed()])
    }

    /// Run the agent with a user message. The agent will loop completions, make tool calls, until
    /// no new messages are available.
    ///
    /// # Errors
    ///
    /// Errors if anything goes wrong, see `AgentError` for more details.
    #[tracing::instrument(skip_all, name = "agent.query", err)]
    pub async fn query(&mut self, query: impl Into<Prompt>) -> Result<(), AgentError> {
        let query = query
            .into()
            .render()
            .map_err(AgentError::FailedToRenderPrompt)?;
        self.run_agent(Some(query), false).await
    }

    /// Adds a tool to an agent at run time
    pub fn add_tool(&mut self, tool: Box<dyn Tool>) {
        if let Some(tool) = self.tools.replace(tool) {
            tracing::debug!("Tool {} already exists, replacing", tool.name());
        }
    }

    /// Modify the tools of the agent at runtime
    ///
    /// Note that toolbox tools, such as mcp tools, are only available here after the agent has
    /// started. They are discovered again on every start, which adds back any that were removed.
    pub fn tools_mut(&mut self) -> &mut HashSet<Box<dyn Tool>> {
        &mut self.tools
    }

    /// Run the agent with a user message once.
    ///
    /// # Errors
    ///
    /// Errors if anything goes wrong, see `AgentError` for more details.
    #[tracing::instrument(skip_all, name = "agent.query_once", err)]
    pub async fn query_once(&mut self, query: impl Into<Prompt>) -> Result<(), AgentError> {
        self.run_agent(Some(query), true).await
    }

    /// Run the agent without a new user message until no new messages are available.
    ///
    /// If a resume is cancelled while pending tools are running, retry on the same agent to
    /// collect their results. Reconstructing an agent from history cannot recover running tasks.
    ///
    /// # Errors
    ///
    /// Errors if anything goes wrong, see `AgentError` for more details.
    #[tracing::instrument(skip_all, name = "agent.run", err)]
    pub async fn run(&mut self) -> Result<(), AgentError> {
        self.run_agent(None::<Prompt>, false).await
    }

    /// Run the agent with without user message. The agent will loop completions, make tool calls,
    /// until
    ///
    /// # Errors
    ///
    /// Errors if anything goes wrong, see `AgentError` for more details.
    #[tracing::instrument(skip_all, name = "agent.run_once", err)]
    pub async fn run_once(&mut self) -> Result<(), AgentError> {
        self.run_agent(None::<Prompt>, true).await
    }

    /// Retrieve the message history of the agent
    ///
    /// # Errors
    ///
    /// Error if the message history cannot be retrieved, e.g. if the context is not set up or a
    /// connection fails
    pub async fn history(&self) -> Result<Vec<ChatMessage>, AgentError> {
        self.context
            .history()
            .await
            .map_err(AgentError::MessageHistoryError)
    }

    pub(crate) async fn run_agent(
        &mut self,
        maybe_query: Option<impl Into<Prompt>>,
        just_once: bool,
    ) -> Result<(), AgentError> {
        let maybe_query = maybe_query
            .map(|q| q.into().render())
            .transpose()
            .map_err(AgentError::FailedToRenderPrompt)?;
        if self.state.is_running() {
            return Err(AgentError::AlreadyRunning);
        }

        if self.state.is_pending() {
            invoke_hooks!(BeforeAll, self);

            if let Some(system_prompt) = &self.system_prompt {
                self.context
                    .add_messages(vec![ChatMessage::System(
                        system_prompt
                            .render()
                            .map_err(AgentError::FailedToRenderSystemPrompt)?,
                    )])
                    .await
                    .map_err(AgentError::MessageHistoryError)?;
            }
        }

        self.load_toolboxes().await?;

        if let Some(query) = maybe_query {
            if cfg!(feature = "langfuse") {
                debug!(langfuse.input = query);
            }
            tracing::debug!("Queueing user message until tool outputs are recorded");
            self.pending_user_messages.push_back(query);
        }

        if self.resume_pending_tools().await? {
            return Ok(());
        }

        self.flush_pending_user_messages().await?;
        invoke_hooks!(OnStart, self);

        self.state = state::State::Running;

        // Once running, every error out of the loop must stop the agent;
        // returning early leaves it `Running` and the next call fails with
        // `AlreadyRunning`.
        if let Err(err) = self.run_loop(just_once).await {
            self.stop_with_error(&err).await;
            tracing::error!(error = ?err, "Agent stopped with error {err}");
            return Err(err);
        }

        // If there are no new messages, ensure we update our state
        self.stop(StopReason::NoNewMessages).await;

        Ok(())
    }

    async fn run_loop(&mut self, just_once: bool) -> Result<(), AgentError> {
        let mut loop_counter = 0;

        while self.is_running()
            && let Some(messages) = self
                .context
                .next_completion()
                .await
                .map_err(AgentError::MessageHistoryError)?
        {
            if let Some(limit) = self.limit
                && loop_counter >= limit
            {
                tracing::warn!("Agent loop limit reached");
                break;
            }

            let pending = pending_tool_calls(&messages);
            if !pending.is_empty() {
                tracing::debug!("Uncompleted tool calls found; invoking tools");
                self.invoke_tools(&pending).await?;
                continue;
            }

            self.step(&messages, loop_counter).await?;

            if just_once {
                break;
            }
            loop_counter += 1;
        }

        Ok(())
    }

    #[tracing::instrument(skip(self, messages), err, fields(otel.name))]
    async fn step(
        &mut self,
        messages: &[ChatMessage],
        step_count: usize,
    ) -> Result<(), AgentError> {
        tracing::Span::current().record("otel.name", format!("step-{step_count}"));

        debug!(
            tools = ?self
                .tools
                .iter()
                .map(|t| t.name())
                .collect::<Vec<_>>()
                ,
            "Running completion for agent with {} new messages",
            messages.len()
        );

        let mut chat_completion_request = ChatCompletionRequest::builder()
            .messages(messages)
            .tool_specs(self.tools.iter().map(swiftide_core::Tool::tool_spec))
            .build()
            .map_err(AgentError::FailedToBuildRequest)?;

        invoke_hooks!(BeforeCompletion, self, &mut chat_completion_request);

        debug!(
            "Calling LLM with the following new messages:\n {}",
            self.context
                .current_new_messages()
                .await
                .map_err(AgentError::MessageHistoryError)?
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(",\n")
        );

        let mut response = if self.streaming {
            let mut last_response = None;
            let mut stream = self.llm.complete_stream(&chat_completion_request).await;

            while let Some(response) = stream.next().await {
                let response = response.map_err(AgentError::CompletionsFailed)?;
                invoke_hooks!(OnStream, self, &response);
                last_response = Some(response);
            }
            tracing::trace!(?last_response, "Streaming completed");
            last_response.ok_or(AgentError::EmptyStream)
        } else {
            self.llm
                .complete(&chat_completion_request)
                .await
                .map_err(AgentError::CompletionsFailed)
        }?;

        // The arg preprocessor helps avoid common llm errors.
        // This must happen as early as possible
        response
            .tool_calls
            .as_deref_mut()
            .map(ArgPreprocessor::preprocess_tool_calls);

        invoke_hooks!(AfterCompletion, self, &mut response);

        let assistant_content = response.message.take();
        let assistant_tool_calls = response.tool_calls.clone();

        let has_assistant_message = assistant_content.is_some()
            || assistant_tool_calls
                .as_ref()
                .is_some_and(|calls| !calls.is_empty());

        if let Some(reasoning_items) = response.reasoning.take() {
            for item in reasoning_items {
                self.add_message(ChatMessage::Reasoning(item)).await?;
            }
        }

        if has_assistant_message {
            self.add_message(ChatMessage::Assistant(
                assistant_content,
                assistant_tool_calls,
            ))
            .await?;
        }

        if let Some(tool_calls) = response.tool_calls {
            self.invoke_tools(&tool_calls).await?;
        }

        invoke_hooks!(AfterEach, self);

        Ok(())
    }

    /// Return the calls left open for feedback.
    async fn invoke_tools<'a>(
        &mut self,
        tool_calls: &'a [ToolCall],
    ) -> Result<Vec<&'a ToolCall>, AgentError> {
        tracing::debug!("LLM returned tool calls: {:?}", tool_calls);

        // Keep ownership until the output reaches history. Only an interrupted
        // batch needs owned keys; the normal path borrows the calls in order.
        let mut batch = scopeguard::guard(
            (
                self,
                VecDeque::<(&ToolCall, DispatchedTool)>::with_capacity(tool_calls.len()),
            ),
            |(agent, outstanding)| {
                for (call, task) in outstanding {
                    agent.interrupted.tools.insert(call.clone(), task);
                }
                if agent.interrupted.tools.is_empty() {
                    agent.interrupted = InterruptedBatch::default();
                    return;
                }
                // A stop from an earlier sibling still applies to the whole batch.
                // Feedback, however, may have been approved before the retry.
                agent.interrupted.stopped = agent
                    .stop_reason()
                    .is_some_and(|reason| !reason.is_feedback_required());
            },
        );
        let (agent, handles) = &mut *batch;
        for tool_call in tool_calls {
            if let Some(task) = agent.interrupted.tools.remove(tool_call) {
                handles.push_back((tool_call, task));
                continue;
            }
            handles.push_back((tool_call, agent.dispatch_tool(tool_call).await));
        }

        agent.interrupted.tools.clear();
        let mut feedback_calls = Vec::new();
        let mut control_stop = agent.interrupted.stopped;
        while let Some((call, task)) = handles.front_mut() {
            let tool_call = *call;
            let span = task.span.clone();
            let output = match task.finish(agent, tool_call).await {
                Ok(output) => output,
                Err(err) => {
                    handles.pop_front();
                    return Err(AgentError::ToolFailedToJoin(
                        tool_call.name().to_owned(),
                        err,
                    ));
                }
            };
            match output {
                Err(error) => {
                    let failed = ToolOutput::fail(error.to_string());
                    span.in_scope(|| trace_tool_output(tool_call, &failed));
                    agent
                        .add_message(ChatMessage::ToolOutput(tool_call.clone(), failed))
                        .await?;
                    if agent.tool_calls_over_limit(tool_call) {
                        tracing::error!(?error, "Tool call failed, retry limit reached: {error}");
                        // Still record the rest of the batch in order.
                        if agent.interrupted.terminal_error.is_none()
                            && let Some(Err(error)) = task.output.take()
                        {
                            agent.interrupted.terminal_error =
                                Some(Box::new((tool_call.clone(), error)));
                        }
                    } else {
                        tracing::warn!(?error, tool_call = ?tool_call, "Tool call failed, retrying");
                    }
                }
                Ok(output) => {
                    span.in_scope(|| trace_tool_output(tool_call, output));
                    control_stop |= output.is_stop()
                        || output.is_feedback_required()
                        || output.is_agent_failed();
                    agent.handle_control_tools(tool_call, output).await;
                    if output.is_feedback_required() {
                        feedback_calls.push(tool_call);
                    } else {
                        agent
                            .add_message(ChatMessage::ToolOutput(tool_call.clone(), output.clone()))
                            .await?;
                    }
                }
            }
            handles.pop_front();
        }

        // An intentional control stop or feedback suspension takes priority over retry limits.
        if let Some(failure) = agent.interrupted.terminal_error.take()
            && !control_stop
        {
            let (tool_call, error) = *failure;
            agent.stop(StopReason::ToolCallsOverLimit(tool_call)).await;
            return Err(error.into());
        }

        Ok(feedback_calls)
    }

    async fn dispatch_tool(&mut self, tool_call: &ToolCall) -> DispatchedTool {
        let tool = self.find_tool_by_name(tool_call.name());
        if tool.is_some() {
            tracing::info!("Calling tool `{}`", tool_call.name());
        } else {
            tracing::warn!("Tool {} not found", tool_call.name());
        }

        let context: Arc<dyn AgentContext> = Arc::clone(&self.context);

        invoke_hooks!(BeforeTool, self, tool_call);

        let tool_span =
            tracing::info_span!("tool", "otel.name" = format!("tool.{}", tool_call.name()),)
                .or_current();

        let handle_tool_call = tool_call.clone();
        let handle = tokio::spawn(
            async move {
                match tool {
                    Some(tool) => tool.invoke(&*context, &handle_tool_call).await,
                    None => Err(ToolError::unknown(anyhow::anyhow!(
                        "Unknown tool '{}'. Use an available tool.",
                        handle_tool_call.name()
                    ))),
                }
            }
            .instrument(tool_span.clone()),
        );

        DispatchedTool {
            handle,
            span: tool_span,
            output: None,
            after_tool_done: false,
        }
    }

    fn find_tool_by_name(&self, tool_name: &str) -> Option<Box<dyn Tool>> {
        self.tools
            .iter()
            .find(|tool| tool.name() == tool_name)
            .cloned()
    }

    // Handle any tool specific output (e.g. stop)
    async fn handle_control_tools(&mut self, tool_call: &ToolCall, output: &ToolOutput) {
        match output {
            ToolOutput::Stop(maybe_message) => {
                tracing::warn!("Stop tool called, stopping agent");
                self.stop(StopReason::RequestedByTool(
                    tool_call.clone(),
                    maybe_message.clone(),
                ))
                .await;
            }
            ToolOutput::FeedbackRequired(maybe_payload) => {
                tracing::warn!("Feedback required, stopping agent");
                self.stop(StopReason::FeedbackRequired {
                    tool_call: tool_call.clone(),
                    payload: maybe_payload.clone(),
                })
                .await;
            }
            ToolOutput::AgentFailed(output) => {
                tracing::warn!("Agent failed, stopping agent");
                self.stop(StopReason::AgentFailed(output.clone())).await;
            }
            _ => (),
        }
    }

    /// Retrieve the system prompt, if it is set.
    pub fn system_prompt(&self) -> Option<&Prompt> {
        self.system_prompt.as_ref()
    }

    /// Retrieve a mutable reference to the system prompt, if it is set.
    ///
    /// Note that the system prompt is rendered only once, when the agent starts for the first time
    pub fn system_prompt_mut(&mut self) -> Option<&mut Prompt> {
        self.system_prompt.as_mut()
    }

    fn tool_calls_over_limit(&mut self, tool_call: &ToolCall) -> bool {
        let mut s = DefaultHasher::new();
        tool_call.hash(&mut s);
        let hash = s.finish();

        let retries = self.tool_retries_counter.entry(hash).or_default();
        let over_limit = *retries >= self.tool_retry_limit;
        *retries += 1;
        over_limit
    }

    /// Add a message to the agent's context
    ///
    /// This will trigger a `OnNewMessage` hook if its present.
    ///
    /// If you want to add a message without triggering the hook, use the context directly.
    ///
    /// # Errors
    ///
    /// Errors if the message cannot be added to the context. With the default in memory context
    /// that is not supposed to happen.
    #[tracing::instrument(skip_all, fields(message = message.to_string()))]
    pub async fn add_message(&self, mut message: ChatMessage) -> Result<(), AgentError> {
        invoke_hooks!(OnNewMessage, self, &mut message);

        self.context
            .add_message(message)
            .await
            .map_err(AgentError::MessageHistoryError)?;
        Ok(())
    }

    /// Tell the agent to stop. It will finish it's current loop and then stop.
    pub async fn stop(&mut self, reason: impl Into<StopReason>) {
        if self.state.is_stopped() {
            return;
        }

        let reason = reason.into();
        invoke_hooks!(OnStop, self, reason.clone(), None);

        if cfg!(feature = "langfuse") {
            debug!(langfuse.output = serde_json::to_string_pretty(&reason).ok());
        }

        self.state = state::State::Stopped(reason);
    }

    pub async fn stop_with_error(&mut self, error: &AgentError) {
        if self.state.is_stopped() {
            return;
        }
        invoke_hooks!(OnStop, self, StopReason::Error, Some(error));

        self.state = state::State::Stopped(StopReason::Error);
    }

    /// Access the agent's context
    pub fn context(&self) -> &dyn AgentContext {
        &self.context
    }

    /// The agent is still running
    pub fn is_running(&self) -> bool {
        self.state.is_running()
    }

    /// The agent stopped
    pub fn is_stopped(&self) -> bool {
        self.state.is_stopped()
    }

    /// The agent has not (ever) started
    pub fn is_pending(&self) -> bool {
        self.state.is_pending()
    }

    /// Get a list of tools available to the agent
    pub fn tools(&self) -> &HashSet<Box<dyn Tool>> {
        &self.tools
    }

    pub fn state(&self) -> &state::State {
        &self.state
    }

    pub fn stop_reason(&self) -> Option<&StopReason> {
        self.state.stop_reason()
    }

    /// Return whether the previous turn stopped without a new query to answer.
    async fn resume_pending_tools(&mut self) -> Result<bool, AgentError> {
        let pending = pending_tool_calls(&self.history().await?);
        if !self.interrupted.tools.is_empty()
            && !pending
                .iter()
                .any(|call| self.interrupted.tools.contains_key(call))
        {
            // The caller has replaced or resolved the interrupted history.
            self.interrupted = InterruptedBatch::default();
        }
        if pending.is_empty() {
            return Ok(false);
        }

        // Run pending tools like any other tools. Restore the previous state
        // on exit (including cancellation) unless a tool or hook stopped us.
        let previous = (!self.interrupted.stopped)
            .then(|| std::mem::replace(&mut self.state, state::State::Running));
        let mut agent = scopeguard::guard(self, |agent| {
            if agent.is_running()
                && let Some(previous) = previous
            {
                agent.state = previous;
            }
        });

        let feedback = agent.invoke_tools(&pending).await?;
        let stopped = agent.is_stopped() && agent.pending_user_messages.is_empty();
        let remaining = pending_tool_calls(&agent.history().await?);
        if remaining.is_empty() {
            return Ok(stopped);
        }

        // A plain resume may leave only the calls that asked for feedback open.
        if stopped
            && agent
                .stop_reason()
                .is_some_and(StopReason::is_feedback_required)
            && remaining.iter().eq(feedback)
        {
            return Ok(true);
        }
        Err(AgentError::UnfulfilledToolCalls)
    }

    async fn flush_pending_user_messages(&mut self) -> Result<(), AgentError> {
        if self.pending_user_messages.is_empty() {
            return Ok(());
        }

        let messages = self
            .pending_user_messages
            .drain(..)
            .map(ChatMessage::new_user)
            .collect();

        self.context
            .add_messages(messages)
            .await
            .map_err(AgentError::MessageHistoryError)?;
        Ok(())
    }

    /// Discovers the tools of every toolbox and registers those that are not registered yet.
    ///
    /// When toolboxes share a tool name, [`DuplicateTools`] decides what happens; by default the
    /// first toolbox wins. Nothing is registered if any toolbox fails to load.
    async fn load_toolboxes(&mut self) -> Result<(), AgentError> {
        let mut toolbox_tools = HashSet::new();
        for toolbox in &self.toolboxes {
            let tools = toolbox
                .available_tools()
                .await
                .map_err(AgentError::ToolBoxFailedToLoad)?;
            for tool in tools {
                if !toolbox_tools.contains(&tool) {
                    toolbox_tools.insert(tool);
                    continue;
                }
                match self.on_duplicate_tools.resolve(tool, toolbox.as_ref()) {
                    Resolution::Skip => {}
                    Resolution::Fail(error) => return Err(AgentError::ToolBoxFailedToLoad(error)),
                    Resolution::Register(tool) => {
                        if toolbox_tools.contains(&tool) {
                            return Err(AgentError::ToolBoxFailedToLoad(anyhow::anyhow!(
                                "Tool `{}` from toolbox `{}` clashes with another tool, even after prefixing",
                                tool.name(),
                                toolbox.name()
                            )));
                        }
                        toolbox_tools.insert(tool);
                    }
                }
            }
        }

        // `extend` keeps a tool that is already registered under the same name, so a toolbox can
        // never shadow a tool that was added directly.
        self.tools.extend(toolbox_tools);

        Ok(())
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
mod unknown_tool_tests;

#[cfg(test)]
mod resume_tests;

#[cfg(test)]
mod tests {

    use serde::ser::Error;
    use swiftide_core::ToolFeedback;
    use swiftide_core::chat_completion::errors::ToolError;
    use swiftide_core::chat_completion::{ChatCompletionResponse, ReasoningItem, ToolCall};
    use swiftide_core::test_utils::MockChatCompletion;

    use super::*;
    use crate::test_utils::{MockHook, MockTool};
    use crate::tools::control::ApprovalRequired;
    use crate::{
        State, assistant, chat_request, chat_response, summary, system, tool_failed, tool_output,
        user,
    };

    #[test_log::test(tokio::test)]
    async fn test_agent_builder_defaults() {
        // Create a prompt
        let mock_llm = MockChatCompletion::new();

        // Build the agent
        let agent = Agent::builder().llm(&mock_llm).build().unwrap();
        assert!(agent.system_prompt().is_none());

        // Check that the context is the default context

        // Check that the default tools are added
        assert!(agent.find_tool_by_name("stop").is_some());

        // Check it does not allow duplicates
        let agent = Agent::builder()
            .tools([Stop::default(), Stop::default()])
            .llm(&mock_llm)
            .build()
            .unwrap();

        assert_eq!(agent.tools.len(), 1);

        // It should include the default tool if a different tool is provided
        let agent = Agent::builder()
            .tools([MockTool::new("mock_tool")])
            .llm(&mock_llm)
            .build()
            .unwrap();

        assert_eq!(agent.tools.len(), 2);
        assert!(agent.find_tool_by_name("mock_tool").is_some());
        assert!(agent.find_tool_by_name("stop").is_some());

        assert!(agent.context().history().await.unwrap().is_empty());
    }

    #[test_log::test(tokio::test)]
    async fn test_agent_tool_calling_loop() {
        let prompt = "Write a poem";
        let mock_llm = MockChatCompletion::new();
        let mock_tool = MockTool::new("mock_tool");

        let chat_request = chat_request! {
            user!("Write a poem");

            tools = [mock_tool.clone()]
        };

        let mock_tool_response = chat_response! {
            "Roses are red";
            tool_calls = ["mock_tool"]

        };

        mock_llm.expect_complete(chat_request.clone(), Ok(mock_tool_response));

        let chat_request = chat_request! {
            user!("Write a poem"),
            assistant!("Roses are red", ["mock_tool"]),
            tool_output!("mock_tool", "Great!");

            tools = [mock_tool.clone()]
        };

        let stop_response = chat_response! {
            "Roses are red";
            tool_calls = ["stop"]
        };

        mock_llm.expect_complete(chat_request, Ok(stop_response));
        mock_tool.expect_invoke_ok("Great!".into(), None);

        let mut agent = Agent::builder()
            .tools([mock_tool])
            .llm(&mock_llm)
            .no_system_prompt()
            .build()
            .unwrap();

        agent.query(prompt).await.unwrap();
    }

    #[test_log::test(tokio::test)]
    async fn test_agent_tool_run_once() {
        let prompt = "Write a poem";
        let mock_llm = MockChatCompletion::new();
        let mock_tool = MockTool::default();

        let chat_request = chat_request! {
            system!("My system prompt"),
            user!("Write a poem");

            tools = [mock_tool.clone()]
        };

        let mock_tool_response = chat_response! {
            "Roses are red";
            tool_calls = ["mock_tool"]

        };

        mock_tool.expect_invoke_ok("Great!".into(), None);
        mock_llm.expect_complete(chat_request.clone(), Ok(mock_tool_response));

        let mut agent = Agent::builder()
            .tools([mock_tool])
            .system_prompt("My system prompt")
            .llm(&mock_llm)
            .build()
            .unwrap();

        agent.query_once(prompt).await.unwrap();
    }

    #[test_log::test(tokio::test)]
    async fn test_agent_tool_via_toolbox_run_once() {
        let prompt = "Write a poem";
        let mock_llm = MockChatCompletion::new();
        let mock_tool = MockTool::default();

        let chat_request = chat_request! {
            system!("My system prompt"),
            user!("Write a poem");

            tools = [mock_tool.clone()]
        };

        let mock_tool_response = chat_response! {
            "Roses are red";
            tool_calls = ["mock_tool"]

        };

        mock_tool.expect_invoke_ok("Great!".into(), None);
        mock_llm.expect_complete(chat_request.clone(), Ok(mock_tool_response));

        let mut agent = Agent::builder()
            .add_toolbox(vec![mock_tool.boxed()])
            .system_prompt("My system prompt")
            .llm(&mock_llm)
            .build()
            .unwrap();

        agent.query_once(prompt).await.unwrap();
    }

    #[test_log::test(tokio::test)]
    async fn the_first_toolbox_wins_when_toolboxes_share_a_tool_name() {
        let first = MockTool::new("search");
        first.expect_invoke_ok("from the first toolbox".into(), None);
        let mut agent = Agent::builder()
            .add_toolbox(vec![first.clone().boxed()])
            .add_toolbox(vec![MockTool::new("search").boxed()])
            .llm(&MockChatCompletion::new())
            .build()
            .unwrap();

        agent.load_toolboxes().await.unwrap();

        let search = agent
            .tools()
            .iter()
            .find(|tool| tool.name() == "search")
            .expect("search is registered");
        let call = ToolCall::builder().name("search").id("1").build().unwrap();
        let output = search.invoke(agent.context(), &call).await.unwrap();

        assert_eq!(output, "from the first toolbox".into());
    }

    #[test_log::test(tokio::test)]
    async fn an_agent_that_fails_on_duplicate_tools_does_not_start() {
        let mut agent = Agent::builder()
            .add_toolbox(vec![MockTool::new("search").boxed()])
            .add_toolbox(vec![MockTool::new("search").boxed()])
            .on_duplicate_tools(DuplicateTools::Fail)
            .llm(&MockChatCompletion::new())
            .build()
            .unwrap();

        let error = agent.load_toolboxes().await.unwrap_err();

        assert!(
            matches!(&error, AgentError::ToolBoxFailedToLoad(source) if source.to_string().contains("`search`")),
            "unexpected error: {error:?}"
        );
        assert!(
            !agent.tools().iter().any(|tool| tool.name() == "search"),
            "a failed load must not register any toolbox tools"
        );
    }

    #[test_log::test(tokio::test)]
    async fn prefixing_duplicate_tools_keeps_both_under_different_names() {
        let first = MockTool::new("search");
        first.expect_invoke_ok("from the first toolbox".into(), None);
        let second = MockTool::new("search");
        second.expect_invoke_ok("from the second toolbox".into(), None);
        let mut agent = Agent::builder()
            .add_toolbox(vec![first.clone().boxed()])
            .add_toolbox(vec![second.clone().boxed()])
            .on_duplicate_tools(DuplicateTools::Prefix)
            .llm(&MockChatCompletion::new())
            .build()
            .unwrap();

        agent.load_toolboxes().await.unwrap();

        let output_of = |name: &str| {
            let tool = agent
                .tools()
                .iter()
                .find(|tool| tool.name() == name)
                .unwrap_or_else(|| panic!("`{name}` is registered"))
                .clone();
            let call = ToolCall::builder().name(name).id("1").build().unwrap();
            let context = agent.context.clone();
            async move { tool.invoke(context.as_ref(), &call).await.unwrap() }
        };
        assert_eq!(output_of("search").await, "from the first toolbox".into());
        assert_eq!(
            output_of("Unnamed_ToolBox_search").await,
            "from the second toolbox".into()
        );
        let spec = agent
            .tools()
            .iter()
            .find(|tool| tool.name() == "Unnamed_ToolBox_search")
            .unwrap()
            .tool_spec();
        assert_eq!(spec.name, "Unnamed_ToolBox_search");
    }

    #[test_log::test(tokio::test)]
    async fn every_start_rediscovers_toolbox_tools() {
        let mut agent = Agent::builder()
            .add_toolbox(vec![MockTool::new("search").boxed()])
            .llm(&MockChatCompletion::new())
            .build()
            .unwrap();

        agent.load_toolboxes().await.unwrap();
        agent.tools_mut().clear();
        agent.load_toolboxes().await.unwrap();

        assert!(agent.tools().iter().any(|tool| tool.name() == "search"));
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_multiple_tool_calls() {
        let prompt = "Write a poem";
        let mock_llm = MockChatCompletion::new();
        let mock_tool = MockTool::new("mock_tool1");
        let mock_tool2 = MockTool::new("mock_tool2");

        let chat_request = chat_request! {
            system!("My system prompt"),
            user!("Write a poem");



            tools = [mock_tool.clone(), mock_tool2.clone()]
        };

        let mock_tool_response = chat_response! {
            "Roses are red";

            tool_calls = ["mock_tool1", "mock_tool2"]

        };

        dbg!(&chat_request);
        mock_tool.expect_invoke_ok("Great!".into(), None);
        mock_tool2.expect_invoke_ok("Great!".into(), None);
        mock_llm.expect_complete(chat_request.clone(), Ok(mock_tool_response));

        let chat_request = chat_request! {
            system!("My system prompt"),
            user!("Write a poem"),
            assistant!("Roses are red", ["mock_tool1", "mock_tool2"]),
            tool_output!("mock_tool1", "Great!"),
            tool_output!("mock_tool2", "Great!");

            tools = [mock_tool.clone(), mock_tool2.clone()]
        };

        let mock_tool_response = chat_response! {
            "Ok!";

            tool_calls = ["stop"]

        };

        mock_llm.expect_complete(chat_request, Ok(mock_tool_response));

        let mut agent = Agent::builder()
            .tools([mock_tool, mock_tool2])
            .system_prompt("My system prompt")
            .llm(&mock_llm)
            .build()
            .unwrap();

        agent.query(prompt).await.unwrap();
    }

    #[test_log::test(tokio::test)]
    async fn test_agent_state_machine() {
        let prompt = "Write a poem";
        let mock_llm = MockChatCompletion::new();

        let chat_request = chat_request! {
            user!("Write a poem");
            tools = []
        };
        let mock_tool_response = chat_response! {
            "Roses are red";
            tool_calls = []
        };

        mock_llm.expect_complete(chat_request.clone(), Ok(mock_tool_response));
        let mut agent = Agent::builder()
            .llm(&mock_llm)
            .no_system_prompt()
            .build()
            .unwrap();

        // Agent has never run and is pending
        assert!(agent.state.is_pending());
        agent.query_once(prompt).await.unwrap();

        // Agent is stopped, there might be more messages
        assert!(agent.state.is_stopped());
    }

    #[test_log::test(tokio::test)]
    async fn test_summary() {
        let prompt = "Write a poem";
        let mock_llm = MockChatCompletion::new();

        let mock_tool_response = chat_response! {
            "Roses are red";
            tool_calls = []

        };

        let expected_chat_request = chat_request! {
            system!("My system prompt"),
            user!("Write a poem");

            tools = []
        };

        mock_llm.expect_complete(expected_chat_request, Ok(mock_tool_response.clone()));

        let mut agent = Agent::builder()
            .system_prompt("My system prompt")
            .llm(&mock_llm)
            .build()
            .unwrap();

        agent.query_once(prompt).await.unwrap();

        agent
            .context
            .add_message(ChatMessage::new_summary("Summary"))
            .await
            .unwrap();

        let expected_chat_request = chat_request! {
            system!("My system prompt"),
            summary!("Summary"),
            user!("Write another poem");
            tools = []
        };
        mock_llm.expect_complete(expected_chat_request, Ok(mock_tool_response.clone()));

        agent.query_once("Write another poem").await.unwrap();

        agent
            .context
            .add_message(ChatMessage::new_summary("Summary 2"))
            .await
            .unwrap();

        let expected_chat_request = chat_request! {
            system!("My system prompt"),
            summary!("Summary 2"),
            user!("Write a third poem");
            tools = []
        };
        mock_llm.expect_complete(expected_chat_request, Ok(mock_tool_response));

        agent.query_once("Write a third poem").await.unwrap();
    }

    #[test_log::test(tokio::test)]
    async fn test_reasoning_only_completion_is_added_to_history() {
        let prompt = "Plan the fix";
        let mock_llm = MockChatCompletion::new();

        let expected_chat_request = chat_request! {
            user!(prompt);
            tools = []
        };

        let reasoning_item = ReasoningItem {
            id: Some("rs_123".into()),
            summary: vec!["Inspect the failing path".into()],
            content: None,
            encrypted_content: None,
            status: None,
        };

        let reasoning_only_response = ChatCompletionResponse::builder()
            .reasoning(vec![reasoning_item.clone()])
            .build()
            .unwrap();

        mock_llm.expect_complete(expected_chat_request, Ok(reasoning_only_response));

        let mut agent = Agent::builder()
            .llm(&mock_llm)
            .no_system_prompt()
            .build()
            .unwrap();

        agent.query_once(prompt).await.unwrap();

        let history = agent.history().await.unwrap();

        assert_eq!(history.len(), 2);
        assert_eq!(history[0], user!(prompt));
        assert_eq!(history[1], ChatMessage::Reasoning(reasoning_item));
    }

    #[test_log::test(tokio::test)]
    async fn test_agent_hooks() {
        let mock_before_all = MockHook::new("before_all").expect_calls(1).to_owned();
        let mock_on_start_fn = MockHook::new("on_start").expect_calls(1).to_owned();
        let mock_before_completion = MockHook::new("before_completion")
            .expect_calls(2)
            .to_owned();
        let mock_after_completion = MockHook::new("after_completion").expect_calls(2).to_owned();
        let mock_after_each = MockHook::new("after_each").expect_calls(2).to_owned();
        let mock_on_message = MockHook::new("on_message").expect_calls(4).to_owned();
        let mock_on_stop = MockHook::new("on_stop").expect_calls(1).to_owned();

        // Once for mock tool and once for stop
        let mock_before_tool = MockHook::new("before_tool").expect_calls(2).to_owned();
        let mock_after_tool = MockHook::new("after_tool").expect_calls(2).to_owned();

        let prompt = "Write a poem";
        let mock_llm = MockChatCompletion::new();
        let mock_tool = MockTool::default();

        let chat_request = chat_request! {
            user!("Write a poem");

            tools = [mock_tool.clone()]
        };

        let mock_tool_response = chat_response! {
            "Roses are red";
            tool_calls = ["mock_tool"]

        };

        mock_llm.expect_complete(chat_request.clone(), Ok(mock_tool_response));

        let chat_request = chat_request! {
            user!("Write a poem"),
            assistant!("Roses are red", ["mock_tool"]),
            tool_output!("mock_tool", "Great!");

            tools = [mock_tool.clone()]
        };

        let stop_response = chat_response! {
            "Roses are red";
            tool_calls = ["stop"]
        };

        mock_llm.expect_complete(chat_request, Ok(stop_response));
        mock_tool.expect_invoke_ok("Great!".into(), None);

        let mut agent = Agent::builder()
            .tools([mock_tool])
            .llm(&mock_llm)
            .no_system_prompt()
            .before_all(mock_before_all.hook_fn())
            .on_start(mock_on_start_fn.on_start_fn())
            .before_completion(mock_before_completion.before_completion_fn())
            .before_tool(mock_before_tool.before_tool_fn())
            .after_completion(mock_after_completion.after_completion_fn())
            .after_tool(mock_after_tool.after_tool_fn())
            .after_each(mock_after_each.after_each_fn())
            .on_new_message(mock_on_message.message_hook_fn())
            .on_stop(mock_on_stop.stop_hook_fn())
            .build()
            .unwrap();

        agent.query(prompt).await.unwrap();
    }

    #[test_log::test(tokio::test)]
    async fn before_all_can_extend_the_initial_system_prompt() {
        let mock_llm = MockChatCompletion::new();
        mock_llm.expect_complete(
            chat_request! {
                system!("Base\nSkills"),
                user!("Hello"); tools = []
            },
            Ok(chat_response!("Done"; tool_calls = [])),
        );

        let mut agent = Agent::builder()
            .llm(&mock_llm)
            .system_prompt("Base\n{{skills}}")
            .before_all(|agent: &mut Agent| {
                Box::pin(async move {
                    agent
                        .system_prompt_mut()
                        .unwrap()
                        .insert_context_value("skills", "Skills");
                    Ok(())
                })
            })
            .build()
            .unwrap();

        agent.query_once("Hello").await.unwrap();
    }

    #[test_log::test(tokio::test)]
    async fn test_agent_loop_limit() {
        let prompt = "Generate content"; // Example prompt
        let mock_llm = MockChatCompletion::new();
        let mock_tool = MockTool::new("mock_tool");

        let chat_request = chat_request! {
            user!(prompt);
            tools = [mock_tool.clone()]
        };
        mock_tool.expect_invoke_ok("Great!".into(), None);

        let mock_tool_response = chat_response! {
            "Some response";
            tool_calls = ["mock_tool"]
        };

        // Set expectations for the mock LLM responses
        mock_llm.expect_complete(chat_request.clone(), Ok(mock_tool_response.clone()));

        // // Response for terminating the loop
        let stop_response = chat_response! {
            "Final response";
            tool_calls = ["stop"]
        };

        mock_llm.expect_complete(chat_request, Ok(stop_response));

        let mut agent = Agent::builder()
            .tools([mock_tool])
            .llm(&mock_llm)
            .no_system_prompt()
            .limit(1) // Setting the loop limit to 1
            .build()
            .unwrap();

        // Run the agent
        agent.query(prompt).await.unwrap();

        // Assert that the remaining message is still in the queue
        let remaining = mock_llm.expectations.lock().unwrap().pop();
        assert!(remaining.is_some());

        // Assert that the agent is stopped after reaching the loop limit
        assert!(agent.is_stopped());
    }

    #[test_log::test(tokio::test)]
    async fn test_tool_retry_mechanism() {
        let prompt = "Execute my tool";
        let mock_llm = MockChatCompletion::new();
        let mock_tool = MockTool::new("retry_tool");

        // Configure mock tool to fail twice. First time is fed back to the LLM, second time is an
        // error
        mock_tool.expect_invoke(
            Err(ToolError::WrongArguments(serde_json::Error::custom(
                "missing `query`",
            ))),
            None,
        );
        mock_tool.expect_invoke(
            Err(ToolError::WrongArguments(serde_json::Error::custom(
                "missing `query`",
            ))),
            None,
        );

        let chat_request = chat_request! {
            user!(prompt);
            tools = [mock_tool.clone()]
        };
        let retry_response = chat_response! {
            "First failing attempt";
            tool_calls = ["retry_tool"]
        };
        mock_llm.expect_complete(chat_request.clone(), Ok(retry_response));

        let chat_request = chat_request! {
            user!(prompt),
            assistant!("First failing attempt", ["retry_tool"]),
            tool_failed!("retry_tool", "arguments for tool failed to parse: missing `query`");

            tools = [mock_tool.clone()]
        };
        let will_fail_response = chat_response! {
            "Finished execution";
            tool_calls = ["retry_tool"]
        };
        mock_llm.expect_complete(chat_request.clone(), Ok(will_fail_response));

        let mut agent = Agent::builder()
            .tools([mock_tool])
            .llm(&mock_llm)
            .no_system_prompt()
            .tool_retry_limit(1) // The test relies on a limit of 2 retries.
            .build()
            .unwrap();

        // Run the agent
        let result = agent.query(prompt).await;

        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("missing `query`"));
        assert!(agent.is_stopped());
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_streaming() {
        let prompt = "Generate content"; // Example prompt
        let mock_llm = MockChatCompletion::new();
        let on_stream_fn = MockHook::new("on_stream").expect_calls(3).to_owned();

        let chat_request = chat_request! {
            user!(prompt);

            tools = []
        };

        let response = chat_response! {
            "one two three";
            tool_calls = ["stop"]
        };

        // Set expectations for the mock LLM responses
        mock_llm.expect_complete(chat_request, Ok(response));

        let mut agent = Agent::builder()
            .llm(&mock_llm)
            .on_stream(on_stream_fn.on_stream_fn())
            .no_system_prompt()
            .build()
            .unwrap();

        // Run the agent
        agent.query(prompt).await.unwrap();

        tracing::debug!("Agent finished running");

        // Assert that the agent is stopped after reaching the loop limit
        assert!(agent.is_stopped());
    }

    #[test_log::test(tokio::test)]
    async fn test_recovering_agent_existing_history() {
        // First, let's run an agent
        let prompt = "Write a poem";
        let mock_llm = MockChatCompletion::new();
        let mock_tool = MockTool::new("mock_tool");

        let chat_request = chat_request! {
            user!("Write a poem");

            tools = [mock_tool.clone()]
        };

        let mock_tool_response = chat_response! {
            "Roses are red";
            tool_calls = ["mock_tool"]

        };

        mock_llm.expect_complete(chat_request.clone(), Ok(mock_tool_response));

        let chat_request = chat_request! {
            user!("Write a poem"),
            assistant!("Roses are red", ["mock_tool"]),
            tool_output!("mock_tool", "Great!");

            tools = [mock_tool.clone()]
        };

        let stop_response = chat_response! {
            "Roses are red";
            tool_calls = ["stop"]
        };

        mock_llm.expect_complete(chat_request, Ok(stop_response));
        mock_tool.expect_invoke_ok("Great!".into(), None);

        let mut agent = Agent::builder()
            .tools([mock_tool.clone()])
            .llm(&mock_llm)
            .no_system_prompt()
            .build()
            .unwrap();

        agent.query(prompt).await.unwrap();

        // Let's retrieve the history of the agent
        let history = agent.history().await.unwrap();

        // Store it as a string somewhere
        let serialized = serde_json::to_string(&history).unwrap();

        // Retrieve it
        let history: Vec<ChatMessage> =
            serde_json::from_str::<Vec<swiftide_core::chat_completion::ChatMessage>>(&serialized)
                .unwrap()
                .into_iter()
                .map(|message| message.to_owned())
                .collect();

        // Build a context from the history
        let context = DefaultContext::default()
            .with_existing_messages(history)
            .await
            .unwrap()
            .to_owned();

        let stop_output = ToolOutput::stop();
        let expected_chat_request = chat_request! {
            user!("Write a poem"),
            assistant!("Roses are red", ["mock_tool"]),
            tool_output!("mock_tool", "Great!"),
            assistant!("Roses are red", ["stop"]),
            tool_output!("stop", stop_output),
            user!("Try again!");

            tools = [mock_tool.clone()]
        };

        let stop_response = chat_response! {
            "Really stopping now";
            tool_calls = ["stop"]
        };

        mock_llm.expect_complete(expected_chat_request, Ok(stop_response));

        let mut agent = Agent::builder()
            .context(context)
            .tools([mock_tool])
            .llm(&mock_llm)
            .no_system_prompt()
            .build()
            .unwrap();

        agent.query_once("Try again!").await.unwrap();
    }

    #[test_log::test(tokio::test)]
    async fn test_agent_with_approval_required_tool() {
        // Step 1: Build a tool that needs approval.
        let mock_tool = MockTool::default();
        mock_tool.expect_invoke_ok("Great!".into(), None);

        let approval_tool = ApprovalRequired(mock_tool.boxed());

        // Step 2: Set up the mock LLM.
        let mock_llm = MockChatCompletion::new();

        let chat_req1 = chat_request! {
            user!("Request with approval");
            tools = [approval_tool.clone()]
        };
        let chat_resp1 = chat_response! {
            "Completion message";
            tool_calls = ["mock_tool"]
        };
        mock_llm.expect_complete(chat_req1.clone(), Ok(chat_resp1));

        // The response will include the previous request, but no tool output
        // from the required tool
        let chat_req2 = chat_request! {
            user!("Request with approval"),
            assistant!("Completion message", ["mock_tool"]),
            tool_output!("mock_tool", "Great!");
            // Simulate feedback required output
            tools = [approval_tool.clone()]
        };
        let chat_resp2 = chat_response! {
            "Post-feedback message";
            tool_calls = ["stop"]
        };
        mock_llm.expect_complete(chat_req2.clone(), Ok(chat_resp2));

        // Step 3: Wire up the agent.
        let mut agent = Agent::builder()
            .tools([approval_tool])
            .llm(&mock_llm)
            .no_system_prompt()
            .build()
            .unwrap();

        // Step 4: Run agent to trigger approval.
        agent.query_once("Request with approval").await.unwrap();

        assert!(matches!(
            agent.state,
            crate::state::State::Stopped(crate::state::StopReason::FeedbackRequired { .. })
        ));

        let State::Stopped(StopReason::FeedbackRequired { tool_call, .. }) = agent.state.clone()
        else {
            panic!("Expected feedback required");
        };

        // A plain resume before approval must remain paused, without another
        // completion or invocation of the underlying tool.
        agent.run().await.unwrap();
        assert!(matches!(
            agent.stop_reason(),
            Some(StopReason::FeedbackRequired { tool_call: pending, .. }) if pending == &tool_call
        ));
        assert_eq!(
            pending_tool_calls(&agent.history().await.unwrap()),
            vec![tool_call.clone()]
        );

        // Step 5: Simulate feedback, run again and assert finish.
        agent
            .context
            .feedback_received(&tool_call, &ToolFeedback::approved())
            .await
            .unwrap();

        tracing::debug!("running after approval");
        agent.run_once().await.unwrap();
        assert!(agent.is_stopped());
        assert!(pending_tool_calls(&agent.history().await.unwrap()).is_empty());
    }

    #[test_log::test(tokio::test)]
    async fn test_agent_with_approval_required_tool_denied() {
        // Step 1: Build a tool that needs approval.
        let mock_tool = MockTool::default();

        let approval_tool = ApprovalRequired(mock_tool.boxed());

        // Step 2: Set up the mock LLM.
        let mock_llm = MockChatCompletion::new();

        let chat_req1 = chat_request! {
            user!("Request with approval");
            tools = [approval_tool.clone()]
        };
        let chat_resp1 = chat_response! {
            "Completion message";
            tool_calls = ["mock_tool"]
        };
        mock_llm.expect_complete(chat_req1.clone(), Ok(chat_resp1));

        // The response will include the previous request, but no tool output
        // from the required tool
        let chat_req2 = chat_request! {
            user!("Request with approval"),
            assistant!("Completion message", ["mock_tool"]),
            tool_output!("mock_tool", "This tool call was refused");
            // Simulate feedback required output
            tools = [approval_tool.clone()]
        };
        let chat_resp2 = chat_response! {
            "Post-feedback message";
            tool_calls = ["stop"]
        };
        mock_llm.expect_complete(chat_req2.clone(), Ok(chat_resp2));

        // Step 3: Wire up the agent.
        let mut agent = Agent::builder()
            .tools([approval_tool])
            .llm(&mock_llm)
            .no_system_prompt()
            .build()
            .unwrap();

        // Step 4: Run agent to trigger approval.
        agent.query_once("Request with approval").await.unwrap();

        assert!(matches!(
            agent.state,
            crate::state::State::Stopped(crate::state::StopReason::FeedbackRequired { .. })
        ));

        let State::Stopped(StopReason::FeedbackRequired { tool_call, .. }) = agent.state.clone()
        else {
            panic!("Expected feedback required");
        };

        // Step 5: Simulate feedback, run again and assert finish.
        agent
            .context
            .feedback_received(&tool_call, &ToolFeedback::refused())
            .await
            .unwrap();

        tracing::debug!("running after approval");
        agent.run_once().await.unwrap();

        let history = agent.context().history().await.unwrap();
        history
            .iter()
            .rfind(|m| {
                let ChatMessage::ToolOutput(.., ToolOutput::Text(msg)) = m else {
                    return false;
                };
                msg.contains("refused")
            })
            .expect("Could not find refusal message");

        assert!(agent.is_stopped());
    }

    #[test_log::test(tokio::test)]
    async fn test_defers_user_message_until_pending_tool_calls_complete() {
        let mock_llm = MockChatCompletion::new();
        let mock_tool = MockTool::default();
        mock_tool.expect_invoke_ok("Tool done".into(), None);

        let context = DefaultContext::default()
            .with_existing_messages(vec![user!("Hello"), assistant!("Need tool", ["mock_tool"])])
            .await
            .unwrap()
            .to_owned();

        let expected_request = chat_request! {
            user!("Hello"),
            assistant!("Need tool", ["mock_tool"]),
            tool_output!("mock_tool", "Tool done"),
            user!("Next");

            tools = [mock_tool.clone()]
        };

        let response = chat_response! {
            "All set";
            tool_calls = ["stop"]
        };
        mock_llm.expect_complete(expected_request, Ok(response));

        let mut agent = Agent::builder()
            .context(context)
            .tools([mock_tool])
            .llm(&mock_llm)
            .no_system_prompt()
            .build()
            .unwrap();

        agent.query_once("Next").await.unwrap();
    }

    #[test_log::test(tokio::test)]
    async fn test_removing_default_stop_tool() {
        let mock_llm = MockChatCompletion::new();
        let mock_tool = MockTool::new("mock_tool");

        // Build agent with without_default_stop_tool
        let agent = Agent::builder()
            .without_default_stop_tool()
            .tools([mock_tool.clone()])
            .llm(&mock_llm)
            .no_system_prompt()
            .build()
            .unwrap();

        // Check that "stop" tool is NOT included
        assert!(agent.find_tool_by_name("stop").is_none());
        // Check that our provided tool is still present
        assert!(agent.find_tool_by_name("mock_tool").is_some());
    }

    /// Fails `history()` on a single chosen call, standing in for a transient
    /// failure of a remote context backend.
    #[derive(Debug, Default)]
    struct FlakyHistory {
        inner: std::sync::Mutex<Vec<ChatMessage>>,
        calls: std::sync::atomic::AtomicUsize,
        fail_on: usize,
    }

    impl FlakyHistory {
        fn failing_on_call(fail_on: usize) -> Self {
            Self {
                fail_on,
                ..Default::default()
            }
        }
    }

    #[async_trait::async_trait]
    impl swiftide_core::MessageHistory for FlakyHistory {
        async fn history(&self) -> anyhow::Result<Vec<ChatMessage>> {
            if self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1 == self.fail_on {
                anyhow::bail!("history backend unavailable");
            }
            Ok(self.inner.lock().unwrap().clone())
        }

        async fn push_owned(&self, item: ChatMessage) -> anyhow::Result<()> {
            self.inner.lock().unwrap().push(item);
            Ok(())
        }

        async fn overwrite(&self, items: Vec<ChatMessage>) -> anyhow::Result<()> {
            *self.inner.lock().unwrap() = items;
            Ok(())
        }
    }

    #[test_log::test(tokio::test)]
    async fn test_agent_stops_when_the_context_fails_mid_run() {
        let mock_llm = MockChatCompletion::new();
        let chat_request = chat_request! {
            user!("Hello");
            tools = []
        };
        mock_llm.expect_complete(
            chat_request,
            Ok(chat_response! { "Hi there"; tool_calls = [] }),
        );

        // The first `next_completion` inside the loop is the second history
        // read of the run; fail that one.
        let mut context = DefaultContext::default();
        context.with_message_history(FlakyHistory::failing_on_call(2));

        let mut agent = Agent::builder()
            .context(context)
            .llm(&mock_llm)
            .no_system_prompt()
            .build()
            .unwrap();

        let error = agent.query("Hello").await.unwrap_err();
        assert!(matches!(error, AgentError::MessageHistoryError(_)));
        assert!(
            !agent.is_running(),
            "a failed run must not leave the agent running"
        );
        assert!(matches!(
            agent.state(),
            crate::state::State::Stopped(crate::state::StopReason::Error)
        ));

        // Once the context recovers, the same agent can run again
        agent.run().await.unwrap();
        assert!(agent.is_stopped());
    }

    #[test_log::test(tokio::test)]
    async fn tool_stop_preserves_a_stop_from_the_same_completion() {
        let llm = MockChatCompletion::new();
        llm.expect_complete(
            chat_request! { user!("Hello"); tools = [] },
            Ok(chat_response! { "Done"; tool_calls = ["stop"] }),
        );
        let mut agent = Agent::builder()
            .llm(&llm)
            .no_system_prompt()
            .after_completion(|agent: &mut Agent, _| {
                Box::pin(async move {
                    agent.stop("hook").await;
                    Ok(())
                })
            })
            .build()
            .unwrap();

        agent.query_once("Hello").await.unwrap();
        assert_eq!(agent.stop_reason(), Some(&StopReason::Other("hook".into())));
    }

    async fn agent_with_pending_stop(llm: &MockChatCompletion) -> Agent {
        let agent = Agent::builder()
            .llm(llm)
            .no_system_prompt()
            .build()
            .unwrap();
        agent.add_message(user!("Previous task")).await.unwrap();
        agent
            .add_message(assistant!("Stopping", ["stop"]))
            .await
            .unwrap();
        agent
    }

    #[test_log::test(tokio::test)]
    async fn test_stop_tool_during_pending_invocation_stays_stopped() {
        let mut agent = agent_with_pending_stop(&MockChatCompletion::new()).await;
        agent.run().await.unwrap();
        assert!(matches!(
            agent.stop_reason(),
            Some(StopReason::RequestedByTool(..))
        ));
    }

    #[test_log::test(tokio::test)]
    async fn test_new_query_after_pending_stop_is_processed() {
        for just_once in [false, true] {
            let mock_llm = MockChatCompletion::new();
            mock_llm.expect_complete(
                chat_request! {
                    user!("Previous task"),
                    assistant!("Stopping", ["stop"]),
                    tool_output!("stop", ToolOutput::stop()),
                    user!("Next task");
                    tools = []
                },
                Ok(chat_response! { "Next task done"; tool_calls = ["stop"] }),
            );

            let mut agent = agent_with_pending_stop(&mock_llm).await;
            if just_once {
                agent.query_once("Next task").await.unwrap();
            } else {
                agent.query("Next task").await.unwrap();
            }

            assert!(agent.is_stopped());
            assert!(agent.history().await.unwrap().iter().any(|message| {
                matches!(message, ChatMessage::Assistant(Some(text), _) if text == "Next task done")
            }));
        }
    }

    async fn agent_with_approved_stop(builder: &mut AgentBuilder) -> Agent {
        let mock_llm = MockChatCompletion::new();
        let mock_tool = MockTool::default();
        mock_tool.expect_invoke_ok(ToolOutput::stop(), None);
        let approval_tool = ApprovalRequired(mock_tool.boxed());

        mock_llm.expect_complete(
            chat_request! {
                user!("Request with approval");
                tools = [approval_tool.clone()]
            },
            Ok(chat_response! { "Stopping"; tool_calls = ["mock_tool"] }),
        );

        let mut agent = builder
            .tools([approval_tool])
            .llm(&mock_llm)
            .no_system_prompt()
            .build()
            .unwrap();

        agent.query_once("Request with approval").await.unwrap();
        let State::Stopped(StopReason::FeedbackRequired { tool_call, .. }) = agent.state() else {
            panic!("Expected feedback required");
        };
        agent
            .context
            .feedback_received(tool_call, &ToolFeedback::approved())
            .await
            .unwrap();

        agent
    }

    #[test_log::test(tokio::test)]
    async fn test_approved_pending_stop_updates_stop_reason() {
        let mock_on_stop = MockHook::new("on_stop").expect_calls(2).to_owned();
        let mut agent =
            agent_with_approved_stop(Agent::builder().on_stop(mock_on_stop.stop_hook_fn())).await;
        // No further LLM call is expected during this plain resume.
        agent.run().await.unwrap();
        assert!(matches!(
            agent.stop_reason(),
            Some(StopReason::RequestedByTool(..))
        ));
    }

    #[test_log::test(tokio::test)]
    async fn test_dropped_pending_invocation_can_resume_again() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        fn cancel_once(calls: Arc<AtomicUsize>) -> impl crate::hooks::BeforeToolFn {
            move |agent: &mut Agent, _| {
                assert!(agent.is_running());
                let call = calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move {
                    // First call requests feedback, the second is interrupted
                    // before dispatch, the third should invoke the tool.
                    if call == 1 {
                        std::future::pending::<()>().await;
                    }
                    Ok(())
                })
            }
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let mut agent =
            agent_with_approved_stop(Agent::builder().before_tool(cancel_once(Arc::clone(&calls))))
                .await;

        {
            let mut resumed = Box::pin(agent.run());
            assert!(futures_util::poll!(&mut resumed).is_pending());
            assert_eq!(calls.load(Ordering::SeqCst), 2);
        }

        assert!(matches!(
            agent.stop_reason(),
            Some(StopReason::FeedbackRequired { .. })
        ));
        agent.run().await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert!(matches!(
            agent.stop_reason(),
            Some(StopReason::RequestedByTool(..))
        ));
    }
}
