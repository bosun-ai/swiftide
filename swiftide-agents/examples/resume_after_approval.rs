//! Exercise pending stops with two live chat completions through Bifrost.
//!
//! Set `OPENAI_BASE_URL` to the gateway's `/v1` endpoint, `OPENAI_API_KEY` to its virtual
//! key, and `OPENAI_MODEL` to a model that supports tools. Run with
//! `cargo run -p swiftide-agents --example resume_after_approval`.
//! The only tool returns a string. Approval here is simulated.

use std::{
    env,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use anyhow::{Context, Result, ensure};
use swiftide_agents::{
    Agent, DefaultContext, StopReason,
    tools::control::{ApprovalRequired, StopWithArgs},
};
use swiftide_core::{
    ToolFeedback,
    chat_completion::{ChatMessage, ToolCall, ToolOutput},
};
use swiftide_integrations::openai::OpenAI;

#[tokio::main]
async fn main() -> Result<()> {
    let model = env::var("OPENAI_MODEL")?;
    let llm = OpenAI::builder()
        .api_base(env::var("OPENAI_BASE_URL")?)
        .api_key(env::var("OPENAI_API_KEY")?)
        .default_prompt_model(&model)
        .use_responses_api(false)
        .build()?;

    let completions = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&completions);
    let mut builder = Agent::builder();
    builder
        .llm(&llm)
        .without_default_stop_tool()
        .add_tool(ApprovalRequired::new(StopWithArgs::default()))
        .limit(2)
        .before_completion(move |_, _| {
            let number = count.fetch_add(1, Ordering::SeqCst) + 1;
            println!("Completion {number} via {model}");
            Box::pin(async { Ok(()) })
        });

    let mut agent = builder.build()?;
    agent
        .query_once("What is 17 + 25? Call stop exactly once with only the digits as output.")
        .await?;
    let call = pending_stop(&agent)?.clone();
    let pending = agent.history().await?;
    ensure!(completions.load(Ordering::SeqCst) == 1);

    approve(&mut agent, "42").await?;
    ensure!(
        completions.load(Ordering::SeqCst) == 1,
        "Approval triggered another completion"
    );
    println!("Approved stop returned 42, no extra completion");

    // Replay the same pending turn with approval and a new question arriving together.
    let mut context = DefaultContext::default();
    let offset = pending.len();
    context.with_existing_messages(pending).await?;
    context.with_tool_feedback([(call.clone(), ToolFeedback::approved())]);
    let mut restored = builder.context(context).no_system_prompt().build()?;
    let next =
        "Add one to the previous answer. Call stop exactly once with only the digits as output.";
    restored.query_once(next).await?;
    ensure!(completions.load(Ordering::SeqCst) == 2);
    let history = restored.history().await?;
    ensure!(
        matches!(history.get(offset..),
        Some([ChatMessage::ToolOutput(tool, ToolOutput::Stop(Some(value))), ChatMessage::User(query), ..])
        if tool == &call && value == "42" && query == next),
        "Expected the approved result before the next question"
    );

    // Polling before approval should leave the second call unanswered.
    let second = pending_stop(&restored)?.clone();
    ensure!(second.id() != call.id());
    restored.run().await?;
    ensure!(pending_stop(&restored)? == &second);
    ensure!(restored.history().await? == history);
    ensure!(completions.load(Ordering::SeqCst) == 2);
    println!("Still waiting for approval, no extra completion");

    approve(&mut restored, "43").await?;
    ensure!(completions.load(Ordering::SeqCst) == 2);
    println!("Queued question returned 43 after approval, two completions total");
    Ok(())
}

fn pending_stop(agent: &Agent) -> Result<&ToolCall> {
    let Some(StopReason::FeedbackRequired { tool_call, .. }) = agent.stop_reason() else {
        anyhow::bail!("Expected a pending stop, got {:?}", agent.stop_reason());
    };
    Ok(tool_call)
}

async fn approve(agent: &mut Agent, expected: &str) -> Result<()> {
    let call = pending_stop(agent)?.clone();
    agent
        .context()
        .feedback_received(&call, &ToolFeedback::approved())
        .await?;
    agent.run().await?;
    let (tool, output) = agent
        .stop_reason()
        .and_then(StopReason::as_requested_by_tool)
        .context("Expected the approved tool to stop the agent")?;
    ensure!(
        tool == &call && output.is_some_and(|value| value == expected),
        "Expected {expected} from the approved stop, got {output:?}"
    );
    Ok(())
}
