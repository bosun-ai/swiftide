<a name="readme-top"></a>

![CI](https://img.shields.io/github/actions/workflow/status/bosun-ai/swiftide/test.yml?style=flat-square)
![Coverage Status](https://img.shields.io/coverallsCoverage/github/bosun-ai/swiftide?style=flat-square)
[![Crate Badge]][Crate]
[![Docs Badge]][API Docs]
[![Contributors][contributors-shield]][contributors-url]
[![Stargazers][stars-shield]][stars-url]
![Discord](https://img.shields.io/discord/1257672801553354802?style=flat-square&link=https%3A%2F%2Fdiscord.gg%2F3jjXYen9UY)
[![MIT License][license-shield]][license-url]
[![LinkedIn][linkedin-shield]][linkedin-url]

<br />
<div align="center">
  <a href="https://github.com/bosun-ai/swiftide">
    <img src="https://raw.githubusercontent.com/bosun-ai/swiftide/master/images/logo.png" alt="Swiftide logo" width="190" height="190">
  </a>

  <h1 align="center">Swiftide</h1>

  <p align="center">
    Composable LLM agents and harness, typed task graphs, and streaming RAG pipelines in Rust.
    <br />
    <a href="https://docs.rs/swiftide/latest/swiftide/"><strong>API docs</strong></a>
    ·
    <a href="https://github.com/bosun-ai/swiftide/tree/master/examples"><strong>Examples</strong></a>
    ·
    <a href="https://swiftide.rs"><strong>Website</strong></a>
    ·
    <a href="https://discord.gg/3jjXYen9UY"><strong>Discord</strong></a>
  </p>
</div>

Swiftide is an opinionated framework for building LLM applications. It gives you
an agent harness, typed task graphs for orchestration, and streaming, composable indexing/query
pipelines for RAG.

<div align="center">
    <img src="images/composition.svg" alt="Swiftide composition overview" width="100%" >
</div>

<details>
  <summary>Table of Contents</summary>

- [Why Swiftide](#why-swiftide)
- [Quick Start](#quick-start)
- [Agent Harness](#agent-harness)
- [Agent Tools and Hooks](#agent-tools-and-hooks)
- [Typed Task Graphs](#typed-task-graphs)
- [RAG Pipelines](#rag-pipelines)
- [Integrations](#integrations)
- [Examples](#examples)
- [Project Status](#project-status)
- [Contributing](#contributing)
- [Core Team Members](#core-team-members)
- [License](#license)

</details>

## Why Swiftide

- Build agents that loop over LLM calls, tool calls, lifecycle hooks, and stop conditions.
- Compose prompt steps, agents, command executors, and domain-specific Rust code in typed task
  graphs.
- Fan out work into parallel branches and join typed results back into one task output.
- Pause and resume agents or tasks for human approval, external callbacks, or persisted state.
- Bring tools from local Rust functions, custom `Tool` implementations, or MCP servers.
- Stream large indexing and retrieval workloads through loaders, transformers, embedders, caches,
  and storage backends.
- Trace agent, task, and pipeline execution with `tracing`, metrics, and [OpenTelemetry](examples/observability/README.md).

The core primitives provide the shared interaction model. Around them, use pipelines for data
flows, agents for tool loops, and tasks for graphs of typed hand-offs.

## Quick Start

Swiftide keeps default dependencies light. Start with the agent harness and add the integrations
your application needs.

```sh
cargo add swiftide --features swiftide-agents,openai
cargo add anyhow
cargo add tokio --features macros,rt-multi-thread
```

HTTPS works out of the box: Swiftide's HTTP clients use rustls with a built-in crypto provider.
If your application installs its own process-wide rustls `CryptoProvider` before creating
clients, Swiftide uses that one instead. Redis over `rediss://` needs a process-wide provider; if
none is installed when it connects, Swiftide installs aws-lc-rs.

If using OpenAI, set the API key expected by the OpenAI-compatible integration:

```sh
export OPENAI_API_KEY=...
```

To use another OpenAI-compatible endpoint, such as a gateway, vLLM or LiteLLM, set its URL and key
on the builder:

```rust
let openai = OpenAI::builder()
    .api_base("http://127.0.0.1:8080/v1")
    .api_key("...")
    .default_prompt_model("my-model")
    .build()?;
```

## Agent Harness

Use the agent harness to call a model, run tools, and control when an agent stops. Add tools as
Rust functions or `Tool` implementations, and use hooks to run logic during the agent lifecycle.

`AgentContext` manages conversation history and gives tools access to a `ToolExecutor`. Use the
local executor or run commands in an isolated environment with the
[Docker executor](https://github.com/bosun-ai/swiftide-docker-executor).

```rust
use anyhow::Result;
use swiftide::{
    agents,
    chat_completion::{ToolOutput, errors::ToolError},
    traits::AgentContext,
};

#[swiftide::tool(
    description = "Looks up a Swiftide concept",
    param(name = "concept", description = "Concept to explain")
)]
async fn explain_concept(
    _context: &dyn AgentContext,
    concept: &str,
) -> Result<ToolOutput, ToolError> {
    let explanation = match concept {
        "tasks" => "Tasks compose typed nodes into explicit workflows.",
        "agents" => "Agents run LLM completions, tools, hooks, and stop conditions.",
        "pipelines" => "Pipelines stream data through indexing and retrieval steps.",
        _ => "Swiftide composes agents, task graphs, tools, and RAG pipelines.",
    };

    Ok(explanation.into())
}

#[tokio::main]
async fn main() -> Result<()> {
    let openai = swiftide::integrations::openai::OpenAI::builder()
        .default_prompt_model("gpt-4o-mini")
        .build()?;

    agents::Agent::builder()
        .llm(&openai)
        .tools([explain_concept()])
        .on_new_message(|_, message| {
            println!("{message}");
            Box::pin(async { Ok(()) })
        })
        .limit(8)
        .build()?
        .query("Explain Swiftide tasks and agents in one paragraph.")
        .await?;

    Ok(())
}
```

The agent calls the model, exposes `explain_concept` as a tool, prints new messages, and stops
within the configured turn limit. By default all agents have a tool to stop the loop. This can be customized.

Agent capabilities include:

- function tools through `#[swiftide::tool]`, derived tools, or manual `Tool` implementations
- lifecycle hooks before and after completions, tools, messages, streaming chunks, start, and stop
- local or custom `ToolExecutor` implementations for command/file access
- human-in-the-loop approval via `ApprovalRequired` and feedback-aware contexts
- structured stop and failure payloads with custom JSON schemas
- MCP tools, prompts and resources through a shared client
- streaming responses and reasoning-item handling for providers that support them

Start with [`examples/hello_agents.rs`](https://github.com/bosun-ai/swiftide/blob/master/examples/hello_agents.rs),
then look at the human approval, MCP, streaming, resume, and structured-output examples.

## Agent Tools and Hooks

Use [`swiftide-agents-contrib`](swiftide-agents-contrib/README.md) to add file tools, plans,
context hooks, and lazy executors to your agents. Choose the features you need and register
the components on your agent.

| Feature on `swiftide` | What it provides |
| --- | --- |
| `agents-contrib-file-tools` | Read file pages or selected lines with `ReadFile`, replace text with `ExactReplace`, and edit files with `ApplyPatch`. |
| `agents-contrib-planning` | Track steps and progress with `UpdatePlan`. |
| `agents-contrib-context` | Shorten large tool outputs with `ToolSummarizer` and summarize long conversations with `ContextCompression`. |
| `agents-contrib-lazy-executor` | Start an executor when the agent first needs it with `LazyExecutor`. |

```sh
cargo add swiftide --features agents-contrib-file-tools,agents-contrib-planning
```

Import components from `swiftide::agents_contrib`, for example
`swiftide::agents_contrib::tools::ReadFile` registers `read_file`; add `.with_line_numbers()`
for `read_file_with_line_numbers`. Both accept `file_name`, optional one-based `offset`, and optional
`limit`. Reads default to 2,000 lines, truncate long lines at 2,000 characters, and refuse windows
above the 100,000-character budget. Partial pages explain how to continue.
Contrib features are off by default. See the [crate guide](swiftide-agents-contrib/README.md)
for examples, defaults, and the features to use when depending on the contrib crate directly.

### Use Model Context Protocol (MCP) servers

Enable Swiftide's `mcp` feature and import `swiftide::agents::mcp::McpClient`.
Swiftide re-exports its SDK as `swiftide::agents::mcp::rmcp`. Use it for protocol
types, handlers and transports without adding a separate SDK dependency.
The `mcp` feature includes `rmcp::transport::TokioChildProcess` for local servers over stdio.

Try the [context example](https://github.com/bosun-ai/swiftide/blob/master/swiftide-agents/examples/mcp_context.rs) from the workspace
root with Node.js 24+ and npm installed. It starts the Everything server with `npx`,
calls `get-sum`, reads a resource by URI and resolves a prompt with arguments.
It needs no model credentials.

```sh
cargo run -p swiftide-agents --features mcp --example mcp_context
```

To see an agent select a tool, set `OPENAI_API_KEY` and run the
[agent example](https://github.com/bosun-ai/swiftide/blob/master/examples/agents_mcp_tools.rs). This makes a paid model request.

```sh
cargo run -p swiftide-examples --example agents-mcp
```

`McpClient` implements `ToolBox` directly. Pass a filtered clone to the agent to
keep using the same connection in your application.

```rust
let client = McpClient::connect(transport).await?;
let agent = Agent::builder()
    .llm(&llm)
    .add_toolbox(client.clone().with_name("demo").allow(["get-sum"]))
    .build()?;
let prompts = client.list_prompts().await?;
```

| Who chooses | Operation |
| --- | --- |
| Model | Call server tools exposed through `add_toolbox`. By default all server tools are visible. |
| Application | Discover resources and templates with `list_resources` and `list_resource_templates`. Read a concrete URI with `read_resource`. |
| User | Select a prompt from `list_prompts`. Resolve it with `get_prompt` and review the messages before adding them to the conversation. |

Enable `with_resource_tools()` only if the model may list and read resources itself.
The `allow` and `deny` filters apply only to server tools exposed to the agent.
Direct calls retain all content blocks and structured data, including binary attachments.
See the [client API](https://docs.rs/swiftide-agents/latest/swiftide_agents/mcp/struct.McpClient.html)
for custom handlers, timeouts, error handling and shutdown.

#### Search a remote document library over Streamable HTTP

Use a remote toolbox to give an agent access to an indexed runbook collection in
[Loom](https://github.com/ClickHouse/loom). Set `LOOM_MCP_URL` to the deployment's
`/mcp?toolset=assistant` URL so it lists `loom_knowledge_search`. Set `LOOM_TOKEN`
to a viewer token for the document namespace and use HTTPS for a remote deployment.

Enable Swiftide’s `mcp-http` feature. It includes `mcp` and adds Streamable HTTP with TLS.

```rust
use std::env;

use swiftide::agents::mcp::rmcp::transport::{
    StreamableHttpClientTransport, streamable_http_client::StreamableHttpClientTransportConfig,
};
use swiftide::agents::mcp::McpClient;

async fn loom_toolbox() -> anyhow::Result<McpClient> {
    let config = StreamableHttpClientTransportConfig::with_uri(env::var("LOOM_MCP_URL")?)
        .auth_header(env::var("LOOM_TOKEN")?);
    let transport = StreamableHttpClientTransport::from_config(config);
    let toolbox = McpClient::connect(transport).await?;
    Ok(toolbox.allow(["loom_knowledge_search"]))
}
```

Call `.add_toolbox(loom_toolbox().await?)` on the agent builder in the
[MCP example](https://github.com/bosun-ai/swiftide/blob/master/examples/agents_mcp_tools.rs). The allowlist exposes only document
search to the agent. The viewer token supplies the underlying read permissions.

#### Migrate existing MCP agents

Existing code can keep using `swiftide::agents::tools::mcp::McpToolbox` and
`ToolFilter` with a deprecation warning. The compatibility API keeps the legacy
handshake, mutable configuration, serialized filters, `server:tool` names and
awaitable shutdown. Switch to `McpClient` when you need modern discovery,
resource access or prompts.

| Previous API | Replacement |
| --- | --- |
| `swiftide::agents::tools::mcp::McpToolbox` | `swiftide::agents::mcp::McpClient` |
| `McpToolbox::try_from_transport(transport).await?` | `McpClient::connect(transport).await?` |
| `McpToolbox::from_running_service(service)` | `McpClient::from_running_service(service)` |
| `with_whitelist` and exclusion filters | `allow` and `deny` consume the client and return the configured value. The last filter wins. |
| `cancel().await?` | `cancel()` signals shutdown for all clones. |

When you migrate, agent tool names change from `server:tool` to `server_tool`. Update saved tool references,
approval rules and hooks. Swiftide replaces unsupported characters with underscores
and limits names to 64 characters. On the new client, `with_name` overrides even a nonempty server prefix.
Filters and direct calls still use the original tool names.

## Typed Task Graphs

Tasks are Swiftide's orchestration layer. A task is a typed graph of `TaskNode` steps. Each node has
an input type, output type, and error type; transitions decide where the output goes next.

Tasks are strongly typed at build time. It allows you to compose agents, other swiftide components, and functions to create complex automations.

From [`examples/tasks.rs`](https://github.com/bosun-ai/swiftide/blob/master/examples/tasks.rs).

```rust
use swiftide::{
    prompt::Prompt,
    tasks::{Task, TaskRunOutcome, Transition},
    traits::SimplePrompt,
};
use std::sync::Arc;

let prompt_model: Arc<dyn SimplePrompt> = Arc::new(openai.clone());
let briefing_agent = BriefingAgent::new(agent);
let mut task: Task<Prompt, String> = Task::new();

let brief = task.register_node(prompt_model.clone());
let decide = task.register_node(briefing_agent);
let render = task.register_node(prompt_model);

task.starts_with(brief);
task.register_transition(brief, move |short_brief| {
    decide.transitions_with(short_brief)
})?;
task.register_transition(decide, move |decision: BriefingDecision| {
    Transition::next(
        &render,
        Prompt::from("Write a hand-off note for {{audience}}: {{summary}}")
            .with_context_value("audience", decision.audience)
            .with_context_value("summary", decision.summary),
    )
})?;
task.register_transition(render, task.transitions_to_finish())?;

match task.run(Prompt::from("Summarize the rollout plan")).await? {
    TaskRunOutcome::Completed(note) => println!("{note}"),
    TaskRunOutcome::Paused => println!("Task paused"),
}
```

Task capabilities include:

- closure nodes for small glue steps and `TaskNode` implementations for domain logic
- typed `NodeId` handles, transitions, and join payloads
- static fan-out with explicit joins
- sequential or parallel branch execution
- pause, resume, and reset support
- adapters for prompt-like Swiftide primitives, chat completions, and tool executors
- `TaskAgent` for the simple case where an agent should run as a task node

See [`examples/tasks.rs`](https://github.com/bosun-ai/swiftide/blob/master/examples/tasks.rs) for a
prompt plus custom agent workflow, and
[`examples/tasks_fanout.rs`](https://github.com/bosun-ai/swiftide/blob/master/examples/tasks_fanout.rs)
for fan-out and join.

## RAG Pipelines

Swiftide includes first-class indexing and querying pipelines for retrieval-augmented generation.
Pipelines are streaming and composable: load data, transform it, embed it, cache it, store it, then
retrieve and answer with a typed query flow.

```rust
use swiftide::{
    indexing::{self, loaders::FileLoader, transformers::{ChunkCode, Embed, MetadataQACode}},
    integrations::qdrant::Qdrant,
};

async fn index(openai: swiftide::integrations::openai::OpenAI) -> anyhow::Result<()> {
    let qdrant = Qdrant::builder()
        .collection_name("swiftide-code")
        .vector_size(1536)
        .batch_size(50)
        .build()?;

    indexing::Pipeline::from_loader(FileLoader::new(".").with_extensions(&["rs"]))
        .with_default_llm_client(openai.clone())
        .then_chunk(ChunkCode::try_for_language_and_chunk_size("rust", 10..2048)?)
        .then(MetadataQACode::default())
        .then_in_batch(Embed::new(openai))
        .then_store_with(qdrant)
        .run()
        .await?;

    Ok(())
}
```

Indexing supports loaders, caches, chunkers, transformers, batch transformers, embedders, and
storage backends. Query pipelines support query transformation, retrieval, response
transformation, answer generation, hybrid search, reranking patterns, and evaluation.

## Integrations

Swiftide integrations are feature-gated so application builds stay intentional.

| Area | Supported integrations |
| --- | --- |
| LLM providers | OpenAI and Azure OpenAI, Anthropic, Gemini, OpenRouter, AWS Bedrock Converse API, Groq, Ollama, Dashscope |
| Tooling | MCP tools, prompts and resources, local command execution, custom tool executors |
| Storage and retrieval | Qdrant, Redis, LanceDB, PgVector, DuckDB, Redb |
| Loading data | Files, scraping, Fluvio, Kafka, Parquet, executor-backed file streams |
| Code and text processing | Markdown, text splitting, tree-sitter code chunking and metadata |
| Observability | `tracing`, metrics, OpenTelemetry, Langfuse (deprecated) |

## Examples

The [`examples`](https://github.com/bosun-ai/swiftide/tree/master/examples) has a variety of examples.

- Agents: [`hello_agents.rs`](https://github.com/bosun-ai/swiftide/blob/master/examples/hello_agents.rs),
  [`streaming_agents.rs`](https://github.com/bosun-ai/swiftide/blob/master/examples/streaming_agents.rs),
  [`agents_with_human_in_the_loop.rs`](https://github.com/bosun-ai/swiftide/blob/master/examples/agents_with_human_in_the_loop.rs),
  [`agents_mcp_tools.rs`](https://github.com/bosun-ai/swiftide/blob/master/examples/agents_mcp_tools.rs)
- Structured outputs and control tools:
  [`stop_with_args_custom_schema.rs`](https://github.com/bosun-ai/swiftide/blob/master/examples/stop_with_args_custom_schema.rs),
  [`agent_can_fail_custom_schema.rs`](https://github.com/bosun-ai/swiftide/blob/master/examples/agent_can_fail_custom_schema.rs)
- Tasks:
  [`tasks.rs`](https://github.com/bosun-ai/swiftide/blob/master/examples/tasks.rs),
  [`tasks_fanout.rs`](https://github.com/bosun-ai/swiftide/blob/master/examples/tasks_fanout.rs)
- RAG and retrieval:
  [`index_codebase.rs`](https://github.com/bosun-ai/swiftide/blob/master/examples/index_codebase.rs),
  [`query_pipeline.rs`](https://github.com/bosun-ai/swiftide/blob/master/examples/query_pipeline.rs),
  [`hybrid_search.rs`](https://github.com/bosun-ai/swiftide/blob/master/examples/hybrid_search.rs)
- Provider and observability examples:
  [`responses_api.rs`](https://github.com/bosun-ai/swiftide/blob/master/examples/responses_api.rs),
  [`responses_api_reasoning.rs`](https://github.com/bosun-ai/swiftide/blob/master/examples/responses_api_reasoning.rs),
  [`aws_bedrock_agent.rs`](https://github.com/bosun-ai/swiftide/blob/master/examples/aws_bedrock_agent.rs),
  [OpenTelemetry setup](https://github.com/bosun-ai/swiftide/blob/master/examples/observability/README.md)

More background is available on the [Bosun blog](https://blog.bosun.ai/), including posts about
tasks, streaming agents, human-in-the-loop flows, and Rust performance for AI tools.

## Project Status

Swiftide is pre-1.0. APIs can change while the agent harness and task graph APIs settle around
production use. The current API docs and examples are the most reliable source of exact signatures.

Swiftide is part of the [bosun.ai](https://bosun.ai) project.

## Contributing

Contributions are welcome. Read [CONTRIBUTING.md](CONTRIBUTING.md), open an issue for design
discussion, file a
[bug report](https://github.com/bosun-ai/swiftide/issues/new?template=bug_report.md), or propose a
[feature](https://github.com/bosun-ai/swiftide/issues/new?template=feature_request.md). Join the
[Discord](https://discord.gg/3jjXYen9UY) for a faster feedback loop.

Before opening a pull request:

1. Run the focused checks for the crates you changed.
2. Run `cargo +nightly fmt --all -- --check`.
3. Run `cargo clippy --workspace --all-targets --all-features -- -D warnings` when touching shared behavior.
4. Add or update examples, tests, or rustdoc when behavior changes.

AI-generated code is welcome and should be reviewed like any other code. Keep abstractions small,
keep domain logic separate from plumbing, and pay attention to allocations in indexing, querying,
and task execution paths.

AI agents can refer to [AGENTS.md](AGENTS.md) for workspace layout, commands, and expectations.

## Core Team Members

<table>
  <tr>
    <td align="center">
      <a href="https://github.com/timonv">
        <img
          src="https://avatars.githubusercontent.com/u/49373?s=100"
          width="100px;"
          alt=""
        />
        <br /><sub><b>timonv</b></sub>
        <br /><br />
      </a>
    </td>
    <td align="center">
      <a href="https://github.com/tinco">
        <img
          src="https://avatars.githubusercontent.com/u/22532?s=100"
          width="100px;"
          alt=""
        />
        <br /><sub><b>tinco</b></sub>
        <br /><br />
      </a>
    </td>
  </tr>
</table>

## License

Distributed under the MIT License. See [LICENSE](LICENSE) for more information.

<p align="right">(<a href="#readme-top">back to top</a>)</p>

[contributors-shield]: https://img.shields.io/github/contributors/bosun-ai/swiftide.svg?style=flat-square
[contributors-url]: https://github.com/bosun-ai/swiftide/graphs/contributors
[stars-shield]: https://img.shields.io/github/stars/bosun-ai/swiftide.svg?style=flat-square
[stars-url]: https://github.com/bosun-ai/swiftide/stargazers
[license-shield]: https://img.shields.io/github/license/bosun-ai/swiftide.svg?style=flat-square
[license-url]: https://github.com/bosun-ai/swiftide/blob/master/LICENSE
[linkedin-shield]: https://img.shields.io/badge/-LinkedIn-black.svg?style=flat-square&logo=linkedin&colorB=555
[linkedin-url]: https://www.linkedin.com/company/bosun-ai
[Crate Badge]: https://img.shields.io/crates/v/swiftide?logo=rust&style=flat-square&logoColor=E05D44&color=E05D44
[Crate]: https://crates.io/crates/swiftide
[Docs Badge]: https://img.shields.io/docsrs/swiftide?logo=rust&style=flat-square&logoColor=E05D44
[API Docs]: https://docs.rs/swiftide
