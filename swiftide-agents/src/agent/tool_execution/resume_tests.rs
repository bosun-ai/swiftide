use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use swiftide_core::{ToolFeedback, chat_completion::ToolSpec, test_utils::MockChatCompletion};
use tokio::sync::Notify;

use super::*;
use crate::{AgentBuilder, tools::control::Stop};
use crate::{
    test_utils::{MockHook, MockTool},
    tools::control::ApprovalRequired,
};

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

#[test]
fn separate_executions_share_the_retry_limit_for_the_same_action() {
    use std::hash::{BuildHasher, BuildHasherDefault};
    let hasher = BuildHasherDefault::<DefaultHasher>::default();
    let first = call("charge", "one");
    let retry = call("charge", "two");
    assert_eq!(hasher.hash_one(&first), hasher.hash_one(&retry));
    let mut execution = ToolExecution::default();
    assert!(!execution.over_limit(&first, 1));
    assert!(execution.over_limit(&retry, 1));
    assert_ne!(
        hasher.hash_one(ExecutionKey(Arc::new(first))),
        hasher.hash_one(ExecutionKey(Arc::new(retry)))
    );
}

#[tokio::test]
async fn parallel_executions_keep_their_own_results_for_the_same_call_id() {
    let payment = ExecutionKey(Arc::new(call("charge", "invoice")));
    let mut first = ToolExecution::default();
    let mut second = ToolExecution::default();
    let first_charge = Charge {
        receipt: Some("first".into()),
        ..Charge::default()
    };
    let second_charge = Charge {
        receipt: Some("second".into()),
        ..Charge::default()
    };
    let context = Arc::new(crate::DefaultContext::default());
    first.dispatch(
        &payment,
        Some(Box::new(first_charge.clone())),
        context.clone(),
        #[cfg(feature = "otel")]
        "first",
    );
    second.dispatch(
        &payment,
        Some(Box::new(second_charge.clone())),
        context,
        #[cfg(feature = "otel")]
        "second",
    );
    tokio::join!(
        first_charge.started.notified(),
        second_charge.started.notified()
    );

    second_charge.release.notify_one();
    assert_eq!(
        second
            .join(&payment)
            .await
            .unwrap()
            .output
            .as_ref()
            .unwrap(),
        &ToolOutput::text("second")
    );
    assert!(futures_util::poll!(Box::pin(first.join(&payment))).is_pending());
    first_charge.release.notify_one();
    assert_eq!(
        first.join(&payment).await.unwrap().output.as_ref().unwrap(),
        &ToolOutput::text("first")
    );
}

async fn pending(builder: &mut AgentBuilder, calls: Vec<ToolCall>) -> Agent {
    let agent = builder
        .llm(&MockChatCompletion::new())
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

async fn cancel_at(agent: &mut Agent, signal: &Notify) {
    tokio::select! {
        result = agent.run() => panic!("run finished before cancellation: {result:?}"),
        () = signal.notified() => {}
    }
}

#[tokio::test]
async fn retry_waits_for_the_original_charge_after_dispatch() {
    let charge = Charge::default();
    let call = call("charge", "invoice");
    let mut agent = pending(
        Agent::builder().add_tool(charge.clone()),
        vec![call.clone()],
    )
    .await;
    agent.stop("previous turn").await;

    cancel_at(&mut agent, &charge.started).await;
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
    let charge = MockTool::new("charge");
    charge.expect_invoke_ok(ToolOutput::text("paid"), None);
    let after = MockHook::new("after_tool").expect_calls(2).to_owned();
    let before = MockHook::new("before_tool").expect_calls(2).to_owned();
    let saving = Arc::new(Notify::new());
    let signal = saving.clone();
    let pause = Arc::new(AtomicBool::new(true));
    let mut builder = Agent::builder();
    builder
        .add_tool(charge)
        .before_tool(before.before_tool_fn())
        .after_tool(after.after_tool_fn())
        .on_new_message(move |_: &Agent, message: &mut ChatMessage| {
            if matches!(message, ChatMessage::ToolOutput(..)) && pause.swap(false, Ordering::SeqCst)
            {
                signal.notify_one();
                return Box::pin(std::future::pending());
            }
            Box::pin(async { Ok(()) })
        });
    let charge = call("charge", "one");
    let stop = call("stop", "two");
    let mut agent = pending(&mut builder, vec![charge.clone(), stop.clone()]).await;
    cancel_at(&mut agent, &saving).await;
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
    let mut agent = pending(
        Agent::builder().add_tool(charge.clone()),
        vec![stop.clone(), call("charge", "two")],
    )
    .await;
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
    let mut agent = pending(
        Agent::builder().add_tool(charge.clone()),
        vec![missing.clone(), payment.clone()],
    )
    .await;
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

#[tokio::test]
async fn retry_uses_approval_received_while_stopping_for_feedback() {
    let waiting = Arc::new(Notify::new());
    let signal = waiting.clone();
    let mut builder = Agent::builder();
    builder
        .without_default_stop_tool()
        .add_tool(ApprovalRequired::new(Stop::default()))
        .on_stop(
            move |_: &mut Agent, reason: StopReason, _: Option<&AgentError>| {
                if reason.is_feedback_required() {
                    signal.notify_one();
                    return Box::pin(std::future::pending());
                }
                Box::pin(async { Ok(()) })
            },
        );
    let stop = call("stop", "one");
    let mut agent = pending(&mut builder, vec![stop.clone()]).await;
    cancel_at(&mut agent, &waiting).await;
    agent
        .context()
        .feedback_received(&stop, &ToolFeedback::approved())
        .await
        .unwrap();
    tokio::select! {
        result = agent.run() => result.unwrap(),
        () = waiting.notified() => panic!("the approval was ignored"),
    }
    assert_eq!(
        agent.stop_reason(),
        Some(&StopReason::RequestedByTool(stop, None))
    );
}

#[tokio::test]
async fn retry_continues_at_the_interrupted_after_tool_hook() {
    let waiting = Arc::new(Notify::new());
    let signal = waiting.clone();
    let pause = Arc::new(AtomicBool::new(true));
    let mut builder = Agent::builder();
    builder
        .after_tool(
            |_: &mut Agent, _: &ToolCall, output: &mut Result<ToolOutput, ToolError>| {
                assert_eq!(output.as_ref().unwrap(), &ToolOutput::stop());
                *output = Ok(ToolOutput::stop_with_args("paid"));
                Box::pin(async { Ok(()) })
            },
        )
        .after_tool(
            move |_: &mut Agent, _: &ToolCall, output: &mut Result<ToolOutput, ToolError>| {
                if pause.swap(false, Ordering::SeqCst) {
                    signal.notify_one();
                    return Box::pin(std::future::pending());
                }
                assert_eq!(
                    output.as_ref().unwrap(),
                    &ToolOutput::stop_with_args("paid")
                );
                *output = Ok(ToolOutput::stop_with_args("verified"));
                Box::pin(async { Ok(()) })
            },
        );
    let stop = call("stop", "one");
    let mut agent = pending(&mut builder, vec![stop.clone()]).await;
    cancel_at(&mut agent, &waiting).await;
    agent.run().await.unwrap();
    assert_eq!(
        agent.stop_reason(),
        Some(&StopReason::RequestedByTool(stop, Some("verified".into())))
    );
}

#[tokio::test]
async fn approving_a_later_call_preserves_the_stop_already_in_history() {
    let action = MockTool::new("action");
    action.expect_invoke_ok(ToolOutput::text("approved"), None);
    let waiting = Arc::new(Notify::new());
    let signal = waiting.clone();
    let mut builder = Agent::builder();
    builder.add_tool(ApprovalRequired::new(action)).after_tool(
        move |_: &mut Agent, _: &ToolCall, result: &mut Result<ToolOutput, ToolError>| {
            if matches!(result, Ok(ToolOutput::FeedbackRequired(_))) {
                signal.notify_one();
                return Box::pin(std::future::pending());
            }
            Box::pin(async { Ok(()) })
        },
    );
    let stop = call("stop", "one");
    let action = call("action", "two");
    let mut agent = pending(&mut builder, vec![stop.clone(), action.clone()]).await;
    cancel_at(&mut agent, &waiting).await;
    agent
        .context()
        .feedback_received(&action, &ToolFeedback::approved())
        .await
        .unwrap();
    agent.run().await.unwrap();

    assert_eq!(
        agent.stop_reason(),
        Some(&StopReason::RequestedByTool(stop, None))
    );
    assert_eq!(
        agent.history().await.unwrap().last(),
        Some(&ChatMessage::ToolOutput(
            action,
            ToolOutput::text("approved")
        ))
    );
}

#[tokio::test]
async fn feedback_from_a_hook_does_not_repeat_a_completed_charge() {
    let charge = Charge::default();
    charge.release.notify_one();
    let waiting = Arc::new(Notify::new());
    let signal = waiting.clone();
    let pause = Arc::new(AtomicBool::new(true));
    let mut builder = Agent::builder();
    builder
        .add_tool(charge.clone())
        .after_tool(
            |_: &mut Agent, _: &ToolCall, result: &mut Result<ToolOutput, ToolError>| {
                *result = Ok(ToolOutput::feedback_required(None));
                Box::pin(async { Ok(()) })
            },
        )
        .after_tool(
            move |_: &mut Agent, _: &ToolCall, result: &mut Result<ToolOutput, ToolError>| {
                if pause.swap(false, Ordering::SeqCst) {
                    signal.notify_one();
                    return Box::pin(std::future::pending());
                }
                assert!(matches!(result, Ok(ToolOutput::FeedbackRequired(_))));
                *result = Ok(ToolOutput::stop());
                Box::pin(async { Ok(()) })
            },
        );
    let mut agent = pending(&mut builder, vec![call("charge", "invoice")]).await;
    cancel_at(&mut agent, &waiting).await;
    agent.run().await.unwrap();
    assert_eq!(charge.count.load(Ordering::SeqCst), 1);
}

async fn resume_after_approval(action: MockTool) -> Agent {
    let slow = Charge {
        receipt: Some("paid".into()),
        ..Charge::default()
    };
    let approval = call("action", "two");
    let waiting = Arc::new(Notify::new());
    let signal = waiting.clone();
    let pause = Arc::new(AtomicBool::new(true));
    slow.release.notify_one();
    let mut agent = pending(
        Agent::builder()
            .add_tool(ApprovalRequired::new(action))
            .add_tool(slow.clone())
            .after_tool(
                move |_: &mut Agent, call: &ToolCall, _: &mut Result<ToolOutput, ToolError>| {
                    if call.name() == "charge" && pause.swap(false, Ordering::SeqCst) {
                        signal.notify_one();
                        return Box::pin(std::future::pending());
                    }
                    Box::pin(async { Ok(()) })
                },
            ),
        vec![
            call("missing", "one"),
            approval.clone(),
            call("charge", "three"),
        ],
    )
    .await;
    let context = agent.context.clone();
    cancel_at(&mut agent, &waiting).await;
    assert!(
        agent
            .stop_reason()
            .is_some_and(StopReason::is_feedback_required)
    );
    context
        .feedback_received(&approval, &ToolFeedback::approved())
        .await
        .unwrap();
    agent
}

#[tokio::test]
async fn approval_still_takes_priority_over_a_retry_error_after_cancellation() {
    let action = MockTool::new("action");
    action.expect_invoke_ok(ToolOutput::text("approved"), None);
    let mut agent = resume_after_approval(action).await;
    assert!(matches!(agent.resume_tools().await.unwrap(), Resume::Ready));
    assert_eq!(agent.history().await.unwrap().len(), 4);
}

#[tokio::test]
async fn an_approved_action_can_reach_its_own_retry_limit() {
    let action = MockTool::new("action");
    action.expect_invoke(
        Err(ToolError::unknown(anyhow::anyhow!(
            "approved action failed"
        ))),
        None,
    );
    let mut agent = resume_after_approval(action).await;
    assert!(matches!(
        agent.resume_tools().await,
        Err(AgentError::ToolError(_))
    ));
    assert_eq!(
        agent.stop_reason(),
        Some(&StopReason::ToolCallsOverLimit(call("action", "two")))
    );
    assert_eq!(agent.history().await.unwrap().len(), 4);
}

#[derive(Default, Debug)]
struct DelayedReceipt {
    messages: std::sync::Mutex<Vec<ChatMessage>>,
    saving: Arc<Notify>,
    pause: AtomicBool,
    persist_first: bool,
}

#[async_trait::async_trait]
impl swiftide_core::MessageHistory for DelayedReceipt {
    async fn history(&self) -> anyhow::Result<Vec<ChatMessage>> {
        Ok(self.messages.lock().unwrap().clone())
    }
    async fn overwrite(&self, messages: Vec<ChatMessage>) -> anyhow::Result<()> {
        *self.messages.lock().unwrap() = messages;
        Ok(())
    }
    async fn push_owned(&self, item: ChatMessage) -> anyhow::Result<()> {
        if matches!(item, ChatMessage::ToolOutput(..)) && self.pause.swap(false, Ordering::SeqCst) {
            if self.persist_first {
                self.messages.lock().unwrap().push(item);
            }
            self.saving.notify_one();
            return std::future::pending().await;
        }
        self.messages.lock().unwrap().push(item);
        Ok(())
    }
}

#[tokio::test]
async fn a_cancelled_history_write_counts_each_failure_once() {
    for persist_first in [true, false] {
        let saving = Arc::new(Notify::new());
        let mut context = crate::DefaultContext::default();
        context.with_message_history(DelayedReceipt {
            saving: saving.clone(),
            pause: AtomicBool::new(true),
            persist_first,
            ..DelayedReceipt::default()
        });
        let mut agent = Agent::builder()
            .context(context)
            .llm(&MockChatCompletion::new())
            .no_system_prompt()
            .tool_retry_limit(1)
            .build()
            .unwrap();
        agent
            .add_message(ChatMessage::Assistant(
                None,
                Some(vec![call("missing", "one")]),
            ))
            .await
            .unwrap();
        cancel_at(&mut agent, &saving).await;
        assert!(matches!(agent.resume_tools().await.unwrap(), Resume::Ready));
        assert_eq!(agent.history().await.unwrap().len(), 2);
        assert!(matches!(
            agent.run_tools(&[call("missing", "two")]).await,
            Err(AgentError::ToolError(_))
        ));
    }
}

#[tokio::test]
async fn cancelled_query_resumes_the_charge_started_by_the_model() {
    use swiftide_core::chat_completion::{ChatCompletionRequest, ChatCompletionResponse};
    let llm = MockChatCompletion::new();
    let charge = Charge::default();
    let mut agent = Agent::builder()
        .llm(&llm)
        .no_system_prompt()
        .add_tool(charge.clone())
        .build()
        .unwrap();
    let payment = call("charge", "invoice");
    llm.expect_complete(
        ChatCompletionRequest::builder()
            .messages(vec![ChatMessage::new_user("pay")])
            .tool_specs(agent.tools().iter().map(Tool::tool_spec))
            .build()
            .unwrap(),
        Ok(ChatCompletionResponse::builder()
            .tool_calls(vec![payment.clone()])
            .build()
            .unwrap()),
    );
    tokio::select! {
        result = agent.query("pay") => panic!("charge should be waiting: {result:?}"),
        () = charge.started.notified() => {}
    }
    charge.release.notify_one();
    agent.run().await.unwrap();
    assert_eq!(
        agent.stop_reason(),
        Some(&StopReason::RequestedByTool(payment, None))
    );
    assert_eq!(charge.count.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_completed_charge_waits_for_hook_feedback_without_running_again() {
    for (feedback, expected) in [
        (
            ToolFeedback::approved(),
            "Feedback approved for completed tool call",
        ),
        (
            ToolFeedback::refused(),
            "Feedback refused for completed tool call",
        ),
    ] {
        let charge = Charge {
            receipt: Some("private receipt".into()),
            ..Charge::default()
        };
        charge.release.notify_one();
        let payment = call("charge", "invoice");
        let mut agent = pending(
            Agent::builder().add_tool(charge.clone()).after_tool(
                |_: &mut Agent, _: &ToolCall, result: &mut Result<ToolOutput, ToolError>| {
                    *result = Ok(ToolOutput::feedback_required(None));
                    Box::pin(async { Ok(()) })
                },
            ),
            vec![payment.clone()],
        )
        .await;
        agent.run().await.unwrap();
        agent.run().await.unwrap();
        assert_eq!(charge.count.load(Ordering::SeqCst), 1);
        assert!(
            agent
                .stop_reason()
                .is_some_and(StopReason::is_feedback_required)
        );
        agent
            .context()
            .feedback_received(&payment, &feedback)
            .await
            .unwrap();
        assert!(matches!(agent.resume_tools().await.unwrap(), Resume::Ready));
        assert_eq!(charge.count.load(Ordering::SeqCst), 1);
        assert_eq!(
            agent.history().await.unwrap().last(),
            Some(&ChatMessage::ToolOutput(
                payment,
                ToolOutput::text(expected)
            ))
        );
    }
}

#[tokio::test]
async fn persisted_last_failure_still_stops_the_resumed_batch() {
    let saving = Arc::new(Notify::new());
    let mut context = crate::DefaultContext::default();
    context.with_message_history(DelayedReceipt {
        saving: saving.clone(),
        pause: AtomicBool::new(true),
        persist_first: true,
        ..DelayedReceipt::default()
    });
    let missing = call("missing", "one");
    let mut agent = pending(
        Agent::builder().context(context).limit(0usize),
        vec![missing.clone()],
    )
    .await;
    cancel_at(&mut agent, &saving).await;
    assert!(matches!(agent.run().await, Err(AgentError::ToolError(_))));
    assert_eq!(
        agent.stop_reason(),
        Some(&StopReason::ToolCallsOverLimit(missing))
    );
    assert_eq!(agent.history().await.unwrap().len(), 2);
    agent.run().await.unwrap();
}

#[tokio::test]
async fn waiting_for_hook_feedback_preserves_an_earlier_stop() {
    let payment = call("charge", "invoice");
    let stop = call("stop", "done");
    let charge = MockTool::new("charge");
    charge.expect_invoke_ok(ToolOutput::text("paid"), None);
    let mut agent = pending(
        Agent::builder().add_tool(charge).after_tool(
            |_: &mut Agent, call: &ToolCall, output: &mut Result<ToolOutput, ToolError>| {
                if call.name() == "charge" {
                    *output = Ok(ToolOutput::feedback_required(None));
                }
                Box::pin(async { Ok(()) })
            },
        ),
        vec![stop.clone(), payment.clone()],
    )
    .await;
    agent.run().await.unwrap();
    let paused = agent.history().await.unwrap();
    agent.run().await.unwrap();
    assert_eq!(agent.history().await.unwrap(), paused);
    agent
        .context()
        .feedback_received(&payment, &ToolFeedback::approved())
        .await
        .unwrap();
    agent.run().await.unwrap();
    assert_eq!(
        agent.stop_reason(),
        Some(&StopReason::RequestedByTool(stop, None))
    );
}

#[cfg(feature = "otel")]
#[tokio::test]
async fn fast_tool_span_closes_while_earlier_sibling_is_still_running() {
    use tracing_subscriber::{Layer, Registry, layer::Context, prelude::*};

    struct Closed(Arc<Notify>);
    impl Layer<Registry> for Closed {
        fn on_close(&self, id: tracing::Id, ctx: Context<'_, Registry>) {
            if ctx.span(&id).unwrap().name() == "tool" {
                self.0.notify_one();
            }
        }
    }

    let closed = Arc::new(Notify::new());
    let _guard = tracing::subscriber::set_default(Registry::default().with(Closed(closed.clone())));
    let mut execution = ToolExecution::default();
    let slow = Charge::default();
    let fast = Charge::default();
    let context = Arc::new(crate::DefaultContext::default());
    let first = ExecutionKey(Arc::new(call("charge", "slow")));
    let second = ExecutionKey(Arc::new(call("charge", "fast")));
    execution.dispatch(
        &first,
        Some(Box::new(slow.clone())),
        context.clone(),
        "billing",
    );
    execution.dispatch(&second, Some(Box::new(fast.clone())), context, "billing");
    tokio::join!(slow.started.notified(), fast.started.notified());
    fast.release.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(2), closed.notified())
        .await
        .expect("fast tool should close before either result is collected");
    slow.release.notify_one();
    execution.join(&first).await.unwrap();
    execution.join(&second).await.unwrap();
}
