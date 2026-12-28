use std::sync::atomic::{AtomicUsize, Ordering};

use swiftide_core::{chat_completion::ToolSpec, test_utils::MockChatCompletion};
use tokio::sync::Notify;

use super::*;

#[derive(Clone, Debug, Default)]
struct Charge {
    receipt: Option<String>,
    count: Arc<AtomicUsize>,
    started: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait::async_trait]
impl Tool for Charge {
    fn name(&self) -> std::borrow::Cow<'_, str> {
        "charge".into()
    }

    fn tool_spec(&self) -> ToolSpec {
        ToolSpec::builder()
            .name("charge")
            .description("Charge once")
            .build()
            .unwrap()
    }

    async fn invoke(&self, _: &dyn AgentContext, _: &ToolCall) -> Result<ToolOutput, ToolError> {
        if self.count.fetch_add(1, Ordering::SeqCst) == 0 {
            self.started.notify_one();
            self.release.notified().await;
        }
        Ok(self
            .receipt
            .clone()
            .map_or_else(ToolOutput::stop, ToolOutput::text))
    }
}

fn call(name: &str, id: &str) -> ToolCall {
    ToolCall::builder().name(name).id(id).build().unwrap()
}

async fn with_pending_charge(charge: &Charge, calls: Vec<ToolCall>) -> Agent {
    let agent = Agent::builder()
        .llm(&MockChatCompletion::new())
        .add_tool(charge.clone())
        .tool_retry_limit(0)
        .no_system_prompt()
        .build()
        .unwrap();
    agent
        .add_message(ChatMessage::Assistant(None, Some(calls)))
        .await
        .unwrap();
    agent
}

#[tokio::test]
async fn retry_waits_for_the_original_charge_after_dispatch() {
    let charge = Charge::default();
    let call = call("charge", "invoice");
    let mut agent = with_pending_charge(&charge, vec![call.clone()]).await;
    agent.stop("previous turn").await;

    tokio::select! {
        result = agent.run() => panic!("charge should still be running: {result:?}"),
        () = charge.started.notified() => {}
    }
    // A second cancellation while waiting must keep the original handle too.
    assert!(futures_util::poll!(Box::pin(agent.run())).is_pending());
    charge.release.notify_one();
    agent.run().await.unwrap();

    assert_eq!(charge.count.load(Ordering::SeqCst), 1);
    assert_eq!(
        agent.stop_reason(),
        Some(&StopReason::RequestedByTool(call.clone(), None))
    );
    let history = agent.history().await.unwrap();
    assert_eq!(
        &history[1..],
        &[ChatMessage::ToolOutput(call, ToolOutput::stop())]
    );
}

#[tokio::test]
async fn retry_records_completed_tools_in_order_without_repeating_hooks() {
    use crate::test_utils::{MockHook, MockTool};
    use std::sync::atomic::AtomicBool;

    let charge = MockTool::new("charge");
    charge.expect_invoke_ok(ToolOutput::text("paid"), None);
    let after = MockHook::new("after_tool").expect_calls(2).to_owned();
    let before = MockHook::new("before_tool").expect_calls(2).to_owned();
    let saving = Arc::new(Notify::new());
    let signal = saving.clone();
    let pause = Arc::new(AtomicBool::new(true));
    let mut agent = Agent::builder()
        .llm(&MockChatCompletion::new())
        .add_tool(charge)
        .no_system_prompt()
        .before_tool(before.before_tool_fn())
        .after_tool(after.after_tool_fn())
        .on_new_message(move |_: &Agent, message: &mut ChatMessage| {
            if matches!(message, ChatMessage::ToolOutput(..)) && pause.swap(false, Ordering::SeqCst)
            {
                signal.notify_one();
                return Box::pin(std::future::pending());
            }
            Box::pin(async { Ok(()) })
        })
        .build()
        .unwrap();
    let charge = call("charge", "one");
    let stop = call("stop", "two");
    agent
        .add_message(ChatMessage::Assistant(
            None,
            Some(vec![charge.clone(), stop.clone()]),
        ))
        .await
        .unwrap();
    tokio::select! {
        result = agent.run() => panic!("write should be pending: {result:?}"),
        () = saving.notified() => {}
    }
    agent.run().await.unwrap();
    assert_eq!(
        &agent.history().await.unwrap()[1..],
        &[
            ChatMessage::ToolOutput(charge, ToolOutput::text("paid")),
            ChatMessage::ToolOutput(stop, ToolOutput::stop())
        ]
    );
}

async fn interrupt_after_first_output(agent: &mut Agent, charge: &Charge) {
    let context = agent.context.clone();
    let wait = async {
        charge.started.notified().await;
        while context.history().await.unwrap().len() < 2 {
            tokio::task::yield_now().await;
        }
    };
    tokio::select! {
        result = agent.run() => panic!("second tool should be running: {result:?}"),
        () = wait => {}
        () = tokio::time::sleep(std::time::Duration::from_secs(5)) => panic!("first result missing"),
    }
    charge.release.notify_one();
}

#[tokio::test]
async fn retry_preserves_the_first_stop_while_the_second_tool_finishes() {
    let charge = Charge::default();
    let stop = call("stop", "one");
    let mut agent = with_pending_charge(&charge, vec![stop.clone(), call("charge", "two")]).await;
    interrupt_after_first_output(&mut agent, &charge).await;
    agent.run().await.unwrap();
    assert_eq!(
        agent.stop_reason(),
        Some(&StopReason::RequestedByTool(stop, None))
    );
    assert_eq!(charge.count.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn retry_reports_the_first_error_after_saving_the_receipt() {
    let charge = Charge {
        receipt: Some("paid".into()),
        ..Charge::default()
    };
    let missing = call("missing", "one");
    let payment = call("charge", "two");
    let mut agent = with_pending_charge(&charge, vec![missing.clone(), payment.clone()]).await;
    interrupt_after_first_output(&mut agent, &charge).await;
    assert!(matches!(agent.run().await, Err(AgentError::ToolError(_))));
    assert_eq!(
        agent.stop_reason(),
        Some(&StopReason::ToolCallsOverLimit(missing))
    );
    assert_eq!(charge.count.load(Ordering::SeqCst), 1);
    assert_eq!(
        agent.history().await.unwrap().last(),
        Some(&ChatMessage::ToolOutput(payment, ToolOutput::text("paid")))
    );
}
