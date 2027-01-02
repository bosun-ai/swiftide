//! Shared `GenAI` tracing callsites. Export and subscriber configuration belong to applications.
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    time::Instant,
};
use swiftide_core::chat_completion::{
    ChatCompletionRequest, ChatCompletionResponse, ChatCompletionStream, ChatMessage,
    ChatMessageContentPart, Usage, errors::LanguageModelError,
};
use tracing::{Instrument as _, Span, field::Empty};

/// Create one span at the provider boundary, before dispatching the request.
pub fn model_span(provider: &str, model: Option<&str>, batch: Option<usize>, stream: bool) -> Span {
    let separator = if model.is_some() { " " } else { "" };
    if let Some(size) = batch {
        return tracing::info_span!(target: "swiftide::gen_ai", "embeddings",
            otel.name = %format_args!("embeddings{separator}{}",model.unwrap_or_default()),
            otel.kind = if provider == "fastembed" { "internal" } else { "client" },
            gen_ai.operation.name = "embeddings",
            gen_ai.provider.name = provider,
            gen_ai.request.model = model,
            swiftide.batch.size = i64::try_from(size).ok(),
            gen_ai.response.model = Empty,
            gen_ai.usage.input_tokens = Empty,
            error.type = Empty,
            otel.status_code = Empty
        );
    }
    tracing::info_span!(target: "swiftide::gen_ai", "chat",
        otel.name = %format_args!("chat{separator}{}",model.unwrap_or_default()),
        otel.kind = "client",
        gen_ai.operation.name = "chat",
        gen_ai.provider.name = provider,
        gen_ai.request.model = model,
        gen_ai.request.stream = stream.then_some(true),
        gen_ai.request.seed = Empty,
        gen_ai.request.choice.count = Empty,
        gen_ai.request.top_k = Empty,
        gen_ai.request.temperature = Empty,
        gen_ai.request.top_p = Empty,
        gen_ai.request.max_tokens = Empty,
        gen_ai.request.reasoning.level = Empty,
        gen_ai.request.previous_response.id = Empty,
        gen_ai.output.type = Empty,
        gen_ai.prompt.name = Empty,
        gen_ai.conversation.id = Empty,
        openai.request.service_tier = Empty,
        openai.response.service_tier = Empty,
        swiftide.audio.input_tokens = Empty,
        swiftide.audio.output_tokens = Empty,
        gen_ai.response.model = Empty,
        gen_ai.response.id = Empty,
        gen_ai.usage.reasoning.output_tokens = Empty,
        gen_ai.usage.input_tokens = Empty,
        gen_ai.usage.output_tokens = Empty,
        gen_ai.usage.cache_read.input_tokens = Empty,
        gen_ai.usage.cache_write.input_tokens = Empty,
        gen_ai.response.time_to_first_chunk = Empty,
        swiftide.cancelled = Empty,
        error.type = Empty,
        otel.status_code = Empty
    )
}

/// Record provider-reported usage without serializing the response.
pub fn usage(span: &Span, usage: &Usage) {
    if span.is_disabled() {
        return;
    }
    span.record("gen_ai.usage.input_tokens", i64::from(usage.prompt_tokens))
        .record(
            "gen_ai.usage.output_tokens",
            i64::from(usage.completion_tokens),
        )
        .record(
            "gen_ai.usage.cache_write.input_tokens",
            usage.cache_write_input_tokens().map(i64::from),
        );
    if let Some(details) = usage.normalized().details {
        span.record(
            "swiftide.audio.input_tokens",
            details.input.audio_tokens.map(i64::from),
        )
        .record(
            "swiftide.audio.output_tokens",
            details.output.audio_tokens.map(i64::from),
        );
        span.record(
            "gen_ai.usage.reasoning.output_tokens",
            details.output.reasoning_tokens.map(i64::from),
        );
        span.record(
            "gen_ai.usage.cache_read.input_tokens",
            details.input.cached_tokens.map(i64::from),
        );
    }
}

fn failed(span: &Span, err: &LanguageModelError) {
    let kind = match err {
        LanguageModelError::TransientError(_) => "transient",
        LanguageModelError::PermanentError(_) => "permanent",
        LanguageModelError::ContextLengthExceeded(_) => "context_length_exceeded",
    };
    span.in_scope(|| {
        if span.metadata().is_some_and(|meta|meta.name()=="embeddings") {
            tracing::event!(name:"gen_ai.client.embeddings.exception", target:"swiftide::events", tracing::Level::WARN, exception.type=kind);
        } else {
            tracing::event!(name:"gen_ai.client.inference.exception", target:"swiftide::events", tracing::Level::WARN, exception.type=kind);
        }
    });
    span.record("error.type", kind)
        .record("otel.status_code", "ERROR");
}

/// Keep errors low cardinality and avoid exporting provider response bodies.
pub async fn request<T>(
    span: Span,
    future: impl Future<Output = Result<T, LanguageModelError>>,
) -> Result<T, LanguageModelError> {
    if span.is_disabled() {
        return OutsideStream(future).await;
    }
    OutsideStream(future.instrument(span.clone()))
        .await
        .inspect_err(|err| failed(&span, err))
}

// A provider may enter a nested span (e.g. Langfuse) while polling. Scope
// this borrow to a single synchronous poll, never across an await or task hop.
scoped_tls::scoped_thread_local!(static STREAM: Option<StreamState>);

// A provider callback can start a separate model request inside a poll.
// Hide the outer stream for each poll of the nested request, including setup.
#[pin_project::pin_project]
struct OutsideStream<F>(#[pin] F);

impl<F: Future> Future for OutsideStream<F> {
    type Output = F::Output;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let future = self.project().0;
        if STREAM.is_set() {
            STREAM.set(&None, || future.poll(cx))
        } else {
            future.poll(cx)
        }
    }
}

fn with_stream<T>(f: impl FnOnce(&StreamState) -> T) -> Option<T> {
    if STREAM.is_set() {
        STREAM.with(|stream| stream.as_ref().map(f))
    } else {
        None
    }
}

pub fn current_model() -> Span {
    with_stream(|state| state.span.clone()).unwrap_or_else(Span::current)
}

pub fn record_usage(tokens: &Usage) {
    if with_stream(|state| state.latest_usage.set(Some(tokens.clone()))).is_none() {
        usage(&Span::current(), tokens);
    }
}

/// Choices can finish out of order across separate provider events.
pub fn record_finish_reason(index: u32, reason: &'static str) {
    with_stream(|state| {
        // Keep the usual single choice inline. Sparse provider indexes must
        // never dictate an allocation size.
        if index == 0 {
            state.first_reason.set(Some(reason));
        } else {
            state.other_reasons.borrow_mut().insert(index, reason);
        }
    });
}

/// Call once for each decoded provider event carrying new output.
pub fn received_chunk() {
    with_stream(|state| {
        if state.first.replace(false) {
            state.span.record(
                "gen_ai.response.time_to_first_chunk",
                state.started.elapsed().as_secs_f64(),
            );
        }
        tracing::trace!(target: "swiftide::metrics::chunk", parent: &state.span, "output chunk");
    });
}

/// Keep the same request span through setup and polling, including early drop.
pub async fn stream(
    span: Span,
    future: impl Future<Output = ChatCompletionStream>,
) -> ChatCompletionStream {
    if span.is_disabled() {
        return OutsideStream(future).await;
    }
    let state = StreamState {
        first: Cell::new(true),
        started: Instant::now(),
        span,
        finished: Cell::new(false),
        latest_usage: Cell::new(None),
        first_reason: Cell::new(None),
        other_reasons: RefCell::default(),
    };
    let inner = OutsideStream(future.instrument(state.span.clone())).await;
    let mut inner = Some(inner);
    let mut state = Some(state);
    Box::pin(futures_util::stream::poll_fn(move |cx| {
        let (Some(source), Some(active)) = (inner.as_mut(), state.as_ref()) else {
            return std::task::Poll::Ready(None);
        };
        let entered = active.span.enter();
        let item = std::task::ready!(STREAM.set(&state, || source.as_mut().poll_next(cx)));
        match &item {
            Some(Ok(chunk)) => {
                // Some providers repeat cumulative usage on every delta. Keep
                // the latest totals and record them once when the stream closes.
                if let Some(tokens) = &chunk.usage {
                    active.latest_usage.set(Some(tokens.clone()));
                }
            }
            Some(Err(err)) => {
                failed(&active.span, err);
                active.finished.set(true);
            }
            None => active.finished.set(true),
        }
        drop(entered);
        if item.is_none() {
            inner = None;
            state = None;
        }
        std::task::Poll::Ready(item)
    }))
}

struct StreamState {
    span: Span,
    finished: Cell<bool>,
    first: Cell<bool>,
    started: Instant,
    latest_usage: Cell<Option<Usage>>,
    first_reason: Cell<Option<&'static str>>,
    other_reasons: RefCell<BTreeMap<u32, &'static str>>,
}
impl Drop for StreamState {
    fn drop(&mut self) {
        if let Some(tokens) = self.latest_usage.take() {
            usage(&self.span, &tokens);
        }
        super::set_finish_reasons(
            &self.span,
            self.first_reason
                .get()
                .into_iter()
                .chain(self.other_reasons.get_mut().values().copied()),
        );
        if !self.finished.get() {
            let _entered = self.span.enter();
            self.span.record("swiftide.cancelled", true);
        }
    }
}

pub async fn chat(
    provider: &str,
    model: Option<&str>,
    input: &ChatCompletionRequest<'_>,
    call: impl Future<Output = Result<ChatCompletionResponse, LanguageModelError>>,
) -> Result<ChatCompletionResponse, LanguageModelError> {
    let span = model_span(provider, model, None, false);
    request(span, async {
        let response = call.await?;
        crate::details(
            || {
                input
                    .messages()
                    .iter()
                    .rev()
                    .find(|msg| matches!(msg, ChatMessage::User(_) | ChatMessage::UserWithParts(_)))
                    .and_then(|msg| match msg {
                        ChatMessage::User(text) => Some(text.as_str()),
                        ChatMessage::UserWithParts(parts) => {
                            parts.iter().find_map(|part| match part {
                                ChatMessageContentPart::Text { text } => Some(text.as_str()),
                                _ => None,
                            })
                        }
                        _ => None,
                    })
            },
            response.message(),
            provider,
            model,
        );
        Ok(response)
    })
    .await
}
